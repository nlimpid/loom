//! The backend pool.
//!
//! One connection per enabled server, shared by every client. It starts on
//! the first call, or the first list of a server with nothing cached, and
//! stops after `idleSecs` with nothing in flight or when its process exits.
//!
//! A cached `tools/list` is trusted while the connection that produced it
//! is alive, the backend has not said `notifications/tools/list_changed`
//! since, and it is younger than `revalidateSecs`. A list answers from the
//! cache whenever there is one; a call re-lists first when the cache is not
//! trusted, and in the background when it is only old. Every list lands in
//! [`Pool::store_listed`], which compares fingerprints, invalidates read-only
//! caches, syncs thin CLI shims, and broadcasts a change to connected clients.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::anyhow;
use anyhow::Context;
use anyhow::Result;
use serde::Serialize;
use serde_json::json;
use serde_json::Value;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::Mutex;
use tokio::sync::RwLock;
use tokio::task::AbortHandle;
use tokio::task::JoinSet;

use crate::audit::AuditLog;
use crate::audit::NewTrace;
use crate::auth;
use crate::backend::next_generation;
use crate::backend::Connection;
use crate::backend::HttpRefusal;
use crate::backend::ListedTools;
use crate::backend::SchemaEvent;
use crate::commands::Match;
use crate::commands::{self};
use crate::config::CatalogMode;
use crate::config::Config;
use crate::config::ServerConfig;
use crate::config::ServerEnhanceConfig;
use crate::config::ShimMode;
use crate::config::ToolPolicy;
use crate::config::Transport;
use crate::config::{self};
use crate::enhance::CancelledError;
use crate::enhance::EffectiveAnnotations;
use crate::enhance::GuardError;
use crate::enhance::ResponseCache;
use crate::enhance::ServerLimiter;
use crate::enhance::{self};
use crate::names::SEP;
use crate::names::{self};
use crate::protocol::RpcError;
use crate::protocol::Tool;
use crate::protocol::{self};
use crate::saved;
use crate::schema_diff::SchemaDiff;
use crate::schema_diff::{self};
use crate::shims::ShimsReport;
use crate::shims::{self};
use crate::store::RefreshGrant;
use crate::store::Store;
use crate::store::{self};
use crate::tasks::TaskManager;

/// Notices a slow client can miss before it has to list again. Missing one
/// is safe: the next `tools/list` is current, and `tools/call` does not
/// trust the client's cached schema.
const SCHEMA_BUS: usize = 64;

#[derive(Debug, Clone)]
pub struct SchemaNotice {
    pub server: String,
    /// Hex SHA-256 of the server's sorted tool keys. Empty when the re-list
    /// failed.
    pub fingerprint: String,
    /// Router-facing tools after the change. Empty means "list again"; the
    /// client still gets `notifications/tools/list_changed`.
    pub tools: Vec<ExposedTool>,
}

#[derive(Debug, Clone)]
pub struct ExposedTool {
    pub router_name: String,
    pub server: String,
    pub tool: String,
    /// Physical backend server that provides this tool. Equals `server` for
    /// native tools, or the merged provider name when composed via `mergeInto`.
    pub origin_source: String,
    pub spec: Tool,
}

/// Options governing a single enhanced tool execution.
#[derive(Debug, Clone)]
pub struct CallOptions {
    pub confirmed: bool,
    pub source: &'static str,
    pub protocol_version: String,
}

impl Default for CallOptions {
    fn default() -> Self {
        Self {
            confirmed: false,
            source: "mcp",
            protocol_version: protocol::PROTOCOL_VERSION.to_string(),
        }
    }
}

/// Result of one enhanced tool execution, including middleware telemetry.
#[derive(Debug, Clone)]
pub struct CallOutcome {
    pub result: Value,
    pub cached: bool,
    pub retries: u8,
    pub duration_ms: u64,
}

/// Rich view of one tool including policy overlays, effective annotations,
/// upstream icons, and recent schema diff.
#[derive(Debug, Clone)]
pub struct DetailedTool {
    pub exposed: ExposedTool,
    /// Physical backend server that owns this tool (equals `exposed.server`
    /// unless merged from another provider via `mergeInto`).
    pub origin_source: String,
    pub policy: Option<ToolPolicy>,
    pub effective_annotations: EffectiveAnnotations,
    pub upstream_icons: Option<Value>,
    pub enabled: bool,
    pub require_confirm: bool,
    pub changed_at: Option<u64>,
    pub previous_diff: Option<SchemaDiff>,
}

/// Auth state summary exposed in `GET /api/servers`. Never includes tokens.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthSummary {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Runtime call metrics for one server.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerStats {
    pub calls: u64,
    pub errors: u64,
    pub avg_latency_ms: u64,
}

/// Full public view of one configured server for the Control API and UI.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerSnapshot {
    pub name: String,
    pub enabled: bool,
    pub transport: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub manifest_args: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub call_args: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_into: Option<String>,
    pub merge_override: bool,
    pub merged_sources: Vec<String>,
    pub has_headers: bool,
    pub env_keys: Vec<String>,
    /// `"connected" | "idle" | "error" | "disabled"`
    pub status: String,
    pub tool_count: usize,
    pub last_error: Option<String>,
    pub last_changed_at: Option<u64>,
    pub auth: AuthSummary,
    pub stats: ServerStats,
    pub call_secs: Option<u64>,
    pub poll_secs: Option<u64>,
    pub enhance: ServerEnhanceConfig,
    pub active_enhancements: Vec<String>,
}

/// Why a list is wanted. A list answers from any cache and does not start a
/// stopped server; a call needs the schema the running backend has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    List,
    Call,
}

struct Slot {
    cfg: ServerConfig,
    enhance: ServerEnhanceConfig,
    limiter: Arc<ServerLimiter>,
    conn: Option<Arc<Connection>>,
    listed: Option<Listed>,
    /// The list before the last change, and when the change was seen.
    previous: Option<ListedTools>,
    changed_at: Option<SystemTime>,
    /// The last list failure, so a `tools/list` does not dial a failing
    /// server again within `retrySecs`.
    failed: Option<Failure>,
    /// One re-list at a time per server.
    relist: Arc<Mutex<()>>,
    busy: u32,
    /// When the slot last went idle. `None` while a call is in flight or
    /// the connection is already down.
    idle_since: Option<Instant>,
    calls_total: u64,
    errors_total: u64,
    total_latency_ms: u64,
}

#[derive(Debug, Clone)]
struct Listed {
    tools: ListedTools,
    /// When the `tools/list` that produced it was sent.
    at: Instant,
    /// The connection that produced it.
    generation: u64,
    /// Set by `notifications/tools/list_changed` until a list asked after
    /// it lands.
    stale: Option<Instant>,
}

#[derive(Debug, Clone)]
struct Failure {
    at: Instant,
    reason: String,
}

impl Slot {
    /// The cache may be used without asking again: its connection is the
    /// live one and the backend has not said its tools changed since.
    fn trusted(&self) -> bool {
        match (&self.conn, &self.listed) {
            (Some(conn), Some(listed)) => {
                !conn.is_closed()
                    && listed.generation == conn.generation()
                    && listed.stale.is_none()
            }
            _ => false,
        }
    }
}

/// A list this young is not asked for again to explain a rejected call.
const EXPLAIN_MIN_AGE: Duration = Duration::from_secs(2);

pub struct Pool {
    /// The pool's own `Arc`, for work that outlives the caller: the
    /// background re-list, schema pollers, and concurrent lists.
    me: Weak<Pool>,
    slots: RwLock<HashMap<String, Slot>>,
    idle: RwLock<Duration>,
    call_timeout: RwLock<Duration>,
    revalidate: RwLock<Duration>,
    retry: RwLock<Duration>,
    shims_dir: RwLock<PathBuf>,
    shim_mode: RwLock<ShimMode>,
    schema_tx: broadcast::Sender<SchemaNotice>,
    events: mpsc::Sender<SchemaEvent>,
    /// One refresh at a time per server. Linear rotates the refresh token,
    /// so two callers posting the same one leaves the slower holding a
    /// token the server already replaced.
    refresh_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Where the login database is. The daemon and a test both set it;
    /// reading the environment at refresh time would race a test that
    /// points its own login at a temporary directory.
    store_path: PathBuf,
    /// `loom.json`, which a refresh rewrites with the new bearer.
    config_path: PathBuf,
    /// `schemas/` next to the login database: each server's last list, so
    /// a restarted daemon answers `tools/list` without starting anything.
    schemas_dir: PathBuf,
    /// Read-only response cache invalidated per server on schema changes.
    cache: ResponseCache,
    /// Bounded audit trace log & UI event sequence counter.
    audit: Arc<AuditLog>,
    /// Proxy-synthesized MCP async task manager.
    tasks: Arc<TaskManager>,
    /// Cached `resource URI -> owning server` registry for `resources/read`.
    resource_uris: RwLock<HashMap<String, String>>,
    /// Active opt-in background schema polling tasks (`pollSecs`).
    pollers: Mutex<HashMap<String, AbortHandle>>,
}

impl Pool {
    /// `loom.json` for this pool. The daemon's is the user's; a test's is
    /// the directory it passed to [`Pool::start`].
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn store_path(&self) -> &Path {
        &self.store_path
    }

    pub fn audit(&self) -> &Arc<AuditLog> {
        &self.audit
    }

    pub fn tasks(&self) -> &Arc<TaskManager> {
        &self.tasks
    }

    pub async fn shims_dir(&self) -> PathBuf {
        self.shims_dir.read().await.clone()
    }

    pub async fn shim_mode(&self) -> ShimMode {
        *self.shim_mode.read().await
    }

    pub async fn auto_shims(&self) -> bool {
        *self.shim_mode.read().await != ShimMode::Off
    }

    /// `state_dir` holds `loom.json`, `loom.db`, `schemas/`, and `shims/`.
    /// The daemon passes `config::state_dir()`; a test passes its own
    /// directory, so it never writes into the user's and never shares one
    /// with another test.
    pub async fn start(cfg: &Config, state_dir: &Path) -> Arc<Self> {
        let (schema_tx, _) = broadcast::channel(SCHEMA_BUS);
        let (events, mut event_rx) = mpsc::channel::<SchemaEvent>(64);
        let shims_dir = cfg.resolved_shims_dir(state_dir);
        let pool = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            slots: RwLock::new(HashMap::new()),
            idle: RwLock::new(Duration::from_secs(cfg.idle_secs.max(1))),
            call_timeout: RwLock::new(Duration::from_secs(cfg.call_secs.max(1))),
            revalidate: RwLock::new(Duration::from_secs(cfg.revalidate_secs)),
            retry: RwLock::new(Duration::from_secs(cfg.retry_secs)),
            shims_dir: RwLock::new(shims_dir),
            shim_mode: RwLock::new(cfg.effective_shim_mode()),
            schema_tx,
            events,
            refresh_locks: Mutex::new(HashMap::new()),
            store_path: state_dir.join("loom.db"),
            config_path: state_dir.join(config::CONFIG_FILE),
            schemas_dir: state_dir.join("schemas"),
            cache: ResponseCache::new(),
            audit: Arc::new(AuditLog::default()),
            tasks: Arc::new(TaskManager::new()),
            resource_uris: RwLock::new(HashMap::new()),
            pollers: Mutex::new(HashMap::new()),
        });
        // Removals and renames while no daemon ran; `apply_config` handles
        // the ones made while this one runs.
        saved::sweep(&pool.schemas_dir, cfg);
        pool.apply_config_inner(cfg, true).await;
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
    /// A removed server's saved list is deleted, and so is the list of a
    /// name that now points at another backend. A disabled server keeps it.
    pub async fn apply_config(&self, cfg: &Config) {
        self.apply_config_inner(cfg, false).await;
    }

    async fn apply_config_inner(&self, cfg: &Config, defer_shims: bool) {
        *self.idle.write().await = Duration::from_secs(cfg.idle_secs.max(1));
        *self.call_timeout.write().await = Duration::from_secs(cfg.call_secs.max(1));
        *self.revalidate.write().await = Duration::from_secs(cfg.revalidate_secs);
        *self.retry.write().await = Duration::from_secs(cfg.retry_secs);
        let state_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
        *self.shims_dir.write().await = cfg.resolved_shims_dir(state_dir);
        let prev_shim_mode = *self.shim_mode.read().await;
        let next_shim_mode = cfg.effective_shim_mode();
        *self.shim_mode.write().await = next_shim_mode;

        let mut old = self.slots.write().await;
        let mut next = HashMap::new();
        let mut stopped: Vec<Arc<Connection>> = Vec::new();
        let mut forget: Vec<String> = Vec::new();
        let mut poll_targets: Vec<(String, u64)> = Vec::new();
        for server in cfg.enabled() {
            let enhance = cfg.enhance_for(&server.name);
            if let Some(secs) = enhance.poll_secs.filter(|s| *s > 0) {
                poll_targets.push((server.name.clone(), secs));
            }
            if let Some(mut slot) = old.remove(&server.name) {
                if same_backend(&slot.cfg, server) {
                    // A new bearer or env has to go out on a new connection.
                    // The list is the same server's list, so it stays.
                    if slot.cfg.headers != server.headers || slot.cfg.env != server.env {
                        if let Some(conn) = slot.conn.take() {
                            stopped.push(conn);
                        }
                    }
                    if slot.enhance != enhance {
                        self.cache.invalidate_server(&server.name);
                        slot.limiter = Arc::new(ServerLimiter::from_config(&enhance));
                        slot.enhance = enhance;
                    }
                    if slot.cfg.merge_into != server.merge_into
                        || slot.cfg.merge_override != server.merge_override
                    {
                        self.cache.invalidate_server(&server.name);
                        if let Some(old_t) = slot.cfg.merge_target() {
                            self.cache.invalidate_server(old_t);
                        }
                        if let Some(new_t) = server.merge_target() {
                            self.cache.invalidate_server(new_t);
                        }
                    }
                    slot.cfg = server.clone();
                    next.insert(server.name.clone(), slot);
                    continue;
                }
                if let Some(conn) = slot.conn.take() {
                    stopped.push(conn);
                }
                self.cache.invalidate_server(&server.name);
                if let Some(old_t) = slot.cfg.merge_target() {
                    self.cache.invalidate_server(old_t);
                }
                saved::remove(&self.schemas_dir, &server.name);
            }
            let mut slot = fresh_slot(server.clone(), enhance);
            // A list read from disk has generation 0, which no connection
            // has, so it is never trusted: a list answers from it, and the
            // first call lists again through `store_listed`, which tells
            // the clients when the server changed while loom was down.
            if let Some(found) = saved::load(&self.schemas_dir, server) {
                slot.listed = Some(Listed {
                    tools: found.tools,
                    at: Instant::now(),
                    generation: 0,
                    stale: None,
                });
                slot.previous = found.previous;
                slot.changed_at = found.changed_at;
            }
            next.insert(server.name.clone(), slot);
        }
        for (name, slot) in old.drain() {
            if let Some(conn) = slot.conn {
                stopped.push(conn);
            }
            self.cache.invalidate_server(&name);
            if let Some(old_t) = slot.cfg.merge_target() {
                self.cache.invalidate_server(old_t);
            }
            if cfg.server(&name).is_none() {
                forget.push(name);
            }
        }
        *old = next;
        drop(old);
        for name in forget {
            saved::remove(&self.schemas_dir, &name);
        }
        for conn in stopped {
            conn.shutdown().await;
        }
        self.reset_pollers(poll_targets).await;
        let prune_on_off = prev_shim_mode != ShimMode::Off && next_shim_mode == ShimMode::Off;
        if defer_shims {
            if let Some(pool) = self.me.upgrade() {
                tokio::spawn(async move {
                    pool.sync_shims_from_cache(prune_on_off).await;
                });
            }
        } else {
            self.sync_shims_from_cache(prune_on_off).await;
        }
        self.audit.bump_event();
    }

    async fn reset_pollers(&self, targets: Vec<(String, u64)>) {
        let mut pollers = self.pollers.lock().await;
        for (_, handle) in pollers.drain() {
            handle.abort();
        }
        let Some(pool) = self.me.upgrade() else {
            return;
        };
        for (name, secs) in targets {
            let pool = pool.clone();
            let server = name.clone();
            let handle = tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(secs.max(1)));
                // First tick fires immediately; wait one interval before first poll.
                tick.tick().await;
                loop {
                    tick.tick().await;
                    let after = Instant::now();
                    if let Err(e) = pool.relist_held(&server, Some(after)).await {
                        tracing::debug!(%server, "scheduled schema poll failed: {e}");
                    }
                }
            });
            pollers.insert(name, handle.abort_handle());
        }
    }

    async fn on_backend_event(&self, ev: SchemaEvent) {
        match ev {
            SchemaEvent::Closed { server, generation } => {
                let conn = {
                    let mut slots = self.slots.write().await;
                    slots.get_mut(&server).and_then(|slot| {
                        if slot.conn.as_ref().map(|c| c.generation()) != Some(generation) {
                            return None;
                        }
                        slot.idle_since = None;
                        slot.conn.take()
                    })
                };
                // Keep `listed`: a list still answers from it, and the next
                // call dials again and checks it against the new process.
                if let Some(conn) = conn {
                    tracing::info!(%server, "backend exited; the next call starts it again");
                    conn.shutdown().await;
                    self.audit.record(NewTrace {
                        kind: "server_event".into(),
                        source: "daemon".into(),
                        server,
                        tool: None,
                        duration_ms: 0,
                        status: "ok".into(),
                        cached: false,
                        retries: 0,
                        args: None,
                        summary: Some("backend exited; will restart on next call".into()),
                    });
                }
            }
            SchemaEvent::Changed { server, generation } => {
                let now = Instant::now();
                let before = {
                    let mut slots = self.slots.write().await;
                    let Some(slot) = slots.get_mut(&server) else {
                        return;
                    };
                    if slot.conn.as_ref().map(|c| c.generation()) != Some(generation) {
                        return;
                    }
                    slot.listed.as_mut().map(|listed| {
                        listed.stale = Some(now);
                        listed.tools.fingerprint.clone()
                    })
                };
                tracing::info!(%server, "backend reported tools/list_changed");
                let Some(pool) = self.me.upgrade() else {
                    return;
                };
                tokio::spawn(async move {
                    match pool.relist_held(&server, Some(now)).await {
                        Ok(listed) => {
                            if before
                                .as_ref()
                                .is_none_or(|fp| *fp == listed.tools.fingerprint)
                            {
                                pool.broadcast_server(&server, &listed.tools).await;
                            }
                        }
                        Err(e) => {
                            tracing::warn!(%server, "re-list after list_changed failed: {e}");
                            let _ = pool.schema_tx.send(SchemaNotice {
                                server,
                                fingerprint: String::new(),
                                tools: Vec::new(),
                            });
                        }
                    }
                });
            }
        }
    }

    async fn broadcast_server(&self, server: &str, listed: &ListedTools) {
        let target = {
            let slots = self.slots.read().await;
            active_merge_target(&slots, server)
        };
        if let Some(target) = target {
            let tools = self.cached_logical_exposed(&target).await;
            let _ = self.schema_tx.send(SchemaNotice {
                server: target,
                fingerprint: listed.fingerprint.clone(),
                tools,
            });
            return;
        }
        let tools = self.cached_logical_exposed(server).await;
        let _ = self.schema_tx.send(SchemaNotice {
            server: server.to_string(),
            fingerprint: listed.fingerprint.clone(),
            tools,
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
                }
            }
        }
        for conn in stopped {
            tracing::debug!("stopping idle backend");
            conn.shutdown().await;
        }
    }

    async fn timeout_for(&self, name: &str) -> Duration {
        let slots = self.slots.read().await;
        if let Some(target) = active_merge_target(&slots, name) {
            if let Some(secs) = slots.get(&target).and_then(|s| s.enhance.call_secs) {
                return Duration::from_secs(secs.max(1));
            }
        }
        if let Some(secs) = slots.get(name).and_then(|s| s.enhance.call_secs) {
            return Duration::from_secs(secs.max(1));
        }
        drop(slots);
        *self.call_timeout.read().await
    }

    async fn timeout_for_call(&self, logical_server: &str, exec_server: &str) -> Duration {
        let slots = self.slots.read().await;
        if let Some(secs) = slots.get(logical_server).and_then(|s| s.enhance.call_secs) {
            return Duration::from_secs(secs.max(1));
        }
        if exec_server != logical_server {
            if let Some(secs) = slots.get(exec_server).and_then(|s| s.enhance.call_secs) {
                return Duration::from_secs(secs.max(1));
            }
        }
        drop(slots);
        *self.call_timeout.read().await
    }

    async fn connect(&self, name: &str) -> Result<Arc<Connection>> {
        {
            let slots = self.slots.read().await;
            let slot = slots.get(name).ok_or_else(|| anyhow!("no server {name}"))?;
            if let Some(conn) = slot.conn.as_ref().filter(|c| !c.is_closed()) {
                return Ok(conn.clone());
            }
        }
        let mut cfg = {
            let slots = self.slots.read().await;
            slots
                .get(name)
                .ok_or_else(|| anyhow!("no server {name}"))?
                .cfg
                .clone()
        };
        if let Some(bearer) = self.fresh_bearer(&cfg.name).await? {
            cfg.headers
                .insert("Authorization".into(), format!("Bearer {bearer}"));
        }
        let generation = next_generation();
        let conn = Arc::new(Connection::dial(&cfg, self.events.clone(), generation).await?);
        let timeout = self.timeout_for(name).await;
        if let Err(e) = conn.initialize(timeout).await {
            conn.shutdown().await;
            if !stale_token(&e) {
                return Err(e);
            }
            let bearer = match self.refresh_after_rejection(name).await {
                Ok(bearer) => bearer,
                Err(_) => return Err(e),
            };
            cfg.headers
                .insert("Authorization".into(), format!("Bearer {bearer}"));
            let conn =
                Arc::new(Connection::dial(&cfg, self.events.clone(), next_generation()).await?);
            conn.initialize(timeout).await?;
            return self.store_conn(name, conn).await;
        }
        self.store_conn(name, conn).await
    }

    async fn store_conn(&self, name: &str, conn: Arc<Connection>) -> Result<Arc<Connection>> {
        let (existing, exited) = {
            let mut slots = self.slots.write().await;
            let Some(slot) = slots.get_mut(name) else {
                drop(slots);
                conn.shutdown().await;
                return Err(anyhow!("server {name} was removed"));
            };
            match &slot.conn {
                Some(existing) if !existing.is_closed() => (Some(existing.clone()), None),
                _ => {
                    slot.idle_since = None;
                    (None, slot.conn.replace(conn.clone()))
                }
            }
        };
        if let Some(exited) = exited {
            exited.shutdown().await;
        }
        if let Some(existing) = existing {
            conn.shutdown().await;
            return Ok(existing);
        }
        Ok(conn)
    }

    async fn fresh_bearer(&self, name: &str) -> Result<Option<String>> {
        let grant = match Store::open(&self.store_path).and_then(|s| s.refresh_grant(name)) {
            Ok(Some(grant)) if auth::due(grant.expires_at, store::unix_now()) => grant,
            _ => return Ok(None),
        };
        self.refresh_grant(name, &grant).await.map(Some)
    }

    async fn refresh_after_rejection(&self, name: &str) -> Result<String> {
        let grant = Store::open(&self.store_path)
            .and_then(|s| s.refresh_grant(name))?
            .ok_or_else(|| {
                anyhow!("{name}: the token was rejected and there is no refresh token")
            })?;
        let bearer = self.refresh_grant(name, &grant).await?;
        self.drop_conn(name).await;
        Ok(bearer)
    }

    async fn refresh_grant(&self, name: &str, grant: &RefreshGrant) -> Result<String> {
        let lock = {
            let mut locks = self.refresh_locks.lock().await;
            locks
                .entry(name.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _held = lock.lock().await;
        let current = Store::open(&self.store_path).and_then(|s| s.refresh_grant(name))?;
        let Some(current) = current else {
            return Err(anyhow!("{name}: the login was removed while refreshing"));
        };
        if current.refresh_token != grant.refresh_token {
            let cfg = config::load(&self.config_path)?;
            return Store::configured_bearer(&cfg, name)
                .ok_or_else(|| anyhow!("{name}: refreshed, but no bearer was saved"));
        }
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
            .context("refresh client")?;
        match auth::refresh(&http, &current).await {
            Ok(fresh) => {
                let store = Store::open(&self.store_path)?;
                let tools = store.status(name)?.and_then(|s| s.tools).unwrap_or(0);
                let url = store.status(name)?.map(|s| s.url).unwrap_or_default();
                store.signed_in(
                    &self.config_path,
                    name,
                    &url,
                    &fresh.access_token,
                    Some(&fresh.refresh_token),
                    fresh
                        .scope
                        .as_deref()
                        .or(store.status(name)?.and_then(|s| s.scope).as_deref()),
                    tools,
                    fresh.expires_at,
                    &current.token_endpoint,
                    None,
                )?;
                Ok(fresh.access_token)
            }
            Err(e) => {
                if let Ok(store) = Store::open(&self.store_path) {
                    let url = store
                        .status(name)
                        .ok()
                        .flatten()
                        .map(|s| s.url)
                        .unwrap_or_default();
                    let _ = store.failed(name, &url, &e.to_string());
                }
                Err(e)
            }
        }
    }

    async fn drop_conn(&self, name: &str) {
        let conn = {
            let mut slots = self.slots.write().await;
            slots.get_mut(name).and_then(|slot| slot.conn.take())
        };
        if let Some(conn) = conn {
            conn.shutdown().await;
        }
    }

    /// Force-refresh `name`: drops its read-only cache, performs a live
    /// `tools/list` (including any providers merged into `name`), syncs shims,
    /// and reports whether any fingerprint changed.
    pub async fn refresh_server(&self, name: &str) -> Result<(Vec<ExposedTool>, bool)> {
        self.cache.invalidate_server(name);
        let (before, providers, merge_target) = {
            let slots = self.slots.read().await;
            let slot = slots.get(name).ok_or_else(|| anyhow!("no server {name}"))?;
            let before = slot.listed.as_ref().map(|l| l.tools.fingerprint.clone());
            let providers = providers_merged_into(&slots, name);
            let target = active_merge_target(&slots, name);
            (before, providers, target)
        };
        if let Some(target) = &merge_target {
            self.cache.invalidate_server(target);
        }
        let mut any_changed = false;
        let mut any_ok = false;
        let mut first_err = None;
        match self.relist_held(name, Some(Instant::now())).await {
            Ok(listed) => {
                any_ok = true;
                if before.is_some_and(|fp| fp != listed.tools.fingerprint) {
                    any_changed = true;
                }
            }
            Err(e) => first_err = Some(e),
        }
        for (prov, _) in &providers {
            let prov_before = {
                let slots = self.slots.read().await;
                slots
                    .get(prov)
                    .and_then(|s| s.listed.as_ref())
                    .map(|l| l.tools.fingerprint.clone())
            };
            match self.relist_held(prov, Some(Instant::now())).await {
                Ok(listed) => {
                    any_ok = true;
                    if prov_before.is_some_and(|fp| fp != listed.tools.fingerprint) {
                        any_changed = true;
                    }
                }
                Err(e) => {
                    tracing::warn!(server = %prov, "refreshing merged provider failed: {e}");
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if !any_ok {
            return Err(first_err.unwrap_or_else(|| anyhow!("refresh failed for {name}")));
        }
        self.sync_shims_from_cache(false).await;
        let exposed = if merge_target.is_some() {
            let slots = self.slots.read().await;
            slots
                .get(name)
                .and_then(|s| {
                    s.listed
                        .as_ref()
                        .map(|l| expose_filtered(name, &l.tools, &s.enhance))
                })
                .unwrap_or_default()
        } else {
            self.cached_logical_exposed(name).await
        };
        Ok((exposed, any_changed))
    }

    /// Clear runtime connection, error state, and read-only cache for `name`
    /// after signing out or revoking stored OAuth tokens.
    pub async fn reset_server_auth(&self, name: &str) {
        self.drop_conn(name).await;
        self.cache.invalidate_server(name);
        {
            let mut slots = self.slots.write().await;
            if let Some(slot) = slots.get_mut(name) {
                slot.failed = None;
            }
        }
        self.audit.record(NewTrace {
            kind: "server_event".into(),
            source: "auth".into(),
            server: name.to_string(),
            tool: None,
            duration_ms: 0,
            status: "ok".into(),
            cached: false,
            retries: 0,
            args: None,
            summary: Some("cleared stored auth tokens".into()),
        });
    }

    /// Drop any existing backend connection for `name` and dial a fresh one.
    pub async fn reconnect_server(&self, name: &str) -> Result<()> {
        self.drop_conn(name).await;
        self.cache.invalidate_server(name);
        let _ = self.connect(name).await?;
        self.audit.record(NewTrace {
            kind: "server_event".into(),
            source: "ui".into(),
            server: name.to_string(),
            tool: None,
            duration_ms: 0,
            status: "ok".into(),
            cached: false,
            retries: 0,
            args: None,
            summary: Some("reconnected backend".into()),
        });
        Ok(())
    }

    async fn tools_of(&self, name: &str, need: Need) -> Result<ListedTools> {
        Ok(self.lookup(name, need).await?.tools)
    }

    async fn lookup(&self, name: &str, need: Need) -> Result<Listed> {
        enum Next {
            Cached(Listed),
            Revalidate(Listed),
            Relist(Option<Instant>),
            Skip(String),
        }
        let revalidate = *self.revalidate.read().await;
        let retry = *self.retry.read().await;
        let next = {
            let slots = self.slots.read().await;
            let slot = slots.get(name).ok_or_else(|| anyhow!("no server {name}"))?;
            match &slot.listed {
                Some(listed) if listed.stale.is_some() => Next::Relist(listed.stale),
                Some(listed) if slot.trusted() => {
                    if need == Need::List || listed.at.elapsed() < revalidate {
                        Next::Cached(listed.clone())
                    } else {
                        Next::Revalidate(listed.clone())
                    }
                }
                Some(listed) => match need {
                    Need::List => Next::Cached(listed.clone()),
                    Need::Call => Next::Relist(Some(listed.at)),
                },
                None => match (&slot.failed, need) {
                    (Some(failed), Need::List) if failed.at.elapsed() < retry => {
                        Next::Skip(failed.reason.clone())
                    }
                    _ => Next::Relist(None),
                },
            }
        };
        match next {
            Next::Cached(listed) => Ok(listed),
            Next::Revalidate(listed) => {
                if let Some(pool) = self.me.upgrade() {
                    let name = name.to_string();
                    let after = listed.at;
                    tokio::spawn(async move {
                        if let Err(e) = pool.relist_held(&name, Some(after)).await {
                            tracing::warn!(server = %name, "background re-list failed: {e}");
                        }
                    });
                }
                Ok(listed)
            }
            Next::Relist(after) => self.relist(name, after).await,
            Next::Skip(reason) => Err(anyhow!(reason)),
        }
    }

    async fn relist_held(&self, name: &str, after: Option<Instant>) -> Result<Listed> {
        self.with_server(
            name,
            true,
            |_, _| async move { self.relist(name, after).await },
        )
        .await
    }

    async fn relist(&self, name: &str, after: Option<Instant>) -> Result<Listed> {
        let lock = {
            let slots = self.slots.read().await;
            slots
                .get(name)
                .ok_or_else(|| anyhow!("no server {name}"))?
                .relist
                .clone()
        };
        let _held = lock.lock().await;
        {
            let slots = self.slots.read().await;
            let slot = slots.get(name).ok_or_else(|| anyhow!("no server {name}"))?;
            if let Some(listed) = slot.listed.as_ref().filter(|_| slot.trusted()) {
                if after.is_none_or(|after| listed.at > after) {
                    return Ok(listed.clone());
                }
            }
        }
        let timeout = self.timeout_for(name).await;
        let asked = Instant::now();
        let result = async {
            let conn = self.connect(name).await?;
            match conn.list_tools(timeout).await {
                Err(e) if stale_token(&e) => {
                    if self.refresh_after_rejection(name).await.is_err() {
                        return Err(e);
                    }
                    let conn = self.connect(name).await?;
                    Ok((conn.list_tools(timeout).await?, conn.generation()))
                }
                Err(e) => Err(e),
                Ok(listed) => Ok((listed, conn.generation())),
            }
        }
        .await;
        match result {
            Ok((tools, generation)) => Ok(self.store_listed(name, tools, generation, asked).await),
            Err(e) => {
                let mut slots = self.slots.write().await;
                if let Some(slot) = slots.get_mut(name) {
                    slot.failed = Some(Failure {
                        at: Instant::now(),
                        reason: e.to_string(),
                    });
                }
                self.audit.bump_event();
                Err(e)
            }
        }
    }

    async fn store_listed(
        &self,
        name: &str,
        new: ListedTools,
        generation: u64,
        asked: Instant,
    ) -> Listed {
        let mut listed = Listed {
            tools: new,
            at: asked,
            generation,
            stale: None,
        };
        let (changed, first, save) = {
            let mut slots = self.slots.write().await;
            let Some(slot) = slots.get_mut(name) else {
                return listed;
            };
            let old = slot.listed.take();
            let first = old.is_none();
            listed.stale = old.as_ref().and_then(|o| o.stale).filter(|at| *at > asked);
            let changed = match old {
                Some(old) if old.tools.fingerprint != listed.tools.fingerprint => {
                    slot.previous = Some(old.tools);
                    slot.changed_at = Some(SystemTime::now());
                    true
                }
                _ => false,
            };
            slot.listed = Some(listed.clone());
            slot.failed = None;
            if slot.busy == 0 {
                slot.idle_since = Some(Instant::now());
            }
            let save = (changed || first).then(|| saved::Saved {
                tools: listed.tools.clone(),
                previous: slot.previous.clone(),
                changed_at: slot.changed_at,
            });
            (changed, first, save.map(|save| (slot.cfg.clone(), save)))
        };
        if let Some((cfg, save)) = save {
            if let Err(e) = saved::save(&self.schemas_dir, &cfg, &save) {
                tracing::warn!(server = %name, "could not save the tool list: {e}");
            }
        }
        if changed {
            tracing::info!(server = %name, "tools/list changed");
            self.cache.invalidate_server(name);
            let merge_target = {
                let slots = self.slots.read().await;
                active_merge_target(&slots, name)
            };
            if let Some(target) = &merge_target {
                self.cache.invalidate_server(target);
            }
            self.audit.record(NewTrace {
                kind: "schema_change".into(),
                source: "daemon".into(),
                server: name.to_string(),
                tool: None,
                duration_ms: 0,
                status: "ok".into(),
                cached: false,
                retries: 0,
                args: None,
                summary: Some(format!(
                    "tool schema updated ({} tools)",
                    listed.tools.tools.len()
                )),
            });
            self.broadcast_server(name, &listed.tools).await;
        }
        if changed || first {
            self.sync_shims_from_cache(false).await;
        }
        listed
    }

    /// The list before the server's last schema change, and when loom saw
    /// the change.
    pub async fn previous(&self, server: &str) -> Option<(ListedTools, SystemTime)> {
        let slots = self.slots.read().await;
        let slot = slots.get(server)?;
        Some((slot.previous.clone()?, slot.changed_at?))
    }

    /// Previous schema of one tool on logical `server` (checking both `server`
    /// and any providers merged into it) plus when that change was seen.
    pub async fn previous_tool(&self, server: &str, tool: &str) -> Option<(Tool, SystemTime)> {
        let slots = self.slots.read().await;
        let providers = providers_merged_into(&slots, server);
        for (prov, override_flag) in providers.iter().rev() {
            if *override_flag {
                if let Some(slot) = slots.get(prov) {
                    if let (Some(prev), Some(at)) = (&slot.previous, slot.changed_at) {
                        if let Some(t) = prev.tools.iter().find(|t| t.name == tool) {
                            return Some((t.clone(), at));
                        }
                    }
                }
            }
        }
        if let Some(slot) = slots.get(server) {
            if let (Some(prev), Some(at)) = (&slot.previous, slot.changed_at) {
                if let Some(t) = prev.tools.iter().find(|t| t.name == tool) {
                    return Some((t.clone(), at));
                }
            }
        }
        for (prov, _) in &providers {
            if let Some(slot) = slots.get(prov) {
                if let (Some(prev), Some(at)) = (&slot.previous, slot.changed_at) {
                    if let Some(t) = prev.tools.iter().find(|t| t.name == tool) {
                        return Some((t.clone(), at));
                    }
                }
            }
        }
        None
    }

    /// Configured `/mcp` catalog mode for `server` (`Full` or `Progressive`).
    pub async fn catalog_mode_for(&self, server: &str) -> CatalogMode {
        let slots = self.slots.read().await;
        slots
            .get(server)
            .map(|s| s.enhance.catalog_mode)
            .unwrap_or(CatalogMode::Full)
    }

    /// Configured per-tool policy for `(server, tool)` on logical `server`.
    pub async fn tool_policy_for(&self, server: &str, tool: &str) -> Option<ToolPolicy> {
        let slots = self.slots.read().await;
        let slot = slots.get(server)?;
        enhance::find_tool_policy(&slot.enhance, tool).cloned()
    }

    /// Enabled logical servers (excludes providers currently merged into
    /// another enabled server via `mergeInto`).
    pub async fn logical_server_names(&self) -> Vec<String> {
        let slots = self.slots.read().await;
        logical_names_locked(&slots)
    }

    /// One tool of one logical server, for a caller that names both.
    pub async fn tool(&self, server: &str, tool: &str, need: Need) -> Result<Option<ExposedTool>> {
        let detailed = self
            .collect_logical_detailed(server, need, false, false)
            .await?;
        Ok(detailed
            .into_iter()
            .map(|d| d.exposed)
            .find(|t| t.tool == tool))
    }

    /// Curated tools with policies and effective annotations for one logical
    /// server (re-listing if stale or untrusted when `need == Need::Call`).
    pub async fn server_detailed(&self, server: &str, need: Need) -> Result<Vec<DetailedTool>> {
        self.collect_logical_detailed(server, need, false, false)
            .await
    }

    /// Every enabled logical server's curated tools, as the client sees them.
    pub async fn list_all(&self) -> Vec<ExposedTool> {
        self.list_report().await.0
    }

    /// Fast zero-network view of every already-cached tool across enabled
    /// servers (loaded from `schemas/` on startup or prior live lists). Never
    /// dials, spawns, or contacts any backend server.
    pub async fn cached_all_detailed(
        &self,
        server_filter: Option<&str>,
        include_disabled: bool,
    ) -> Vec<DetailedTool> {
        let slots = self.slots.read().await;
        if let Some(filter) = server_filter.filter(|s| !s.is_empty()) {
            let all_names: Vec<&str> = slots.keys().map(String::as_str).collect();
            if let Match::Found(matched) = commands::match_name(filter, all_names) {
                if let Some(target) = active_merge_target(&slots, matched) {
                    let target_enhance = slots
                        .get(&target)
                        .map(|s| s.enhance.clone())
                        .unwrap_or_default();
                    let Some(slot) = slots.get(matched) else {
                        return Vec::new();
                    };
                    let Some(listed) = &slot.listed else {
                        return Vec::new();
                    };
                    let raws = raw_tools_from_slot(matched, &listed.tools, slot);
                    return build_detailed_tools(&target, raws, &target_enhance, include_disabled);
                }
            }
        }

        let logical = logical_names_locked(&slots);
        let names: Vec<String> = match server_filter.filter(|s| !s.is_empty()) {
            Some(filter) => {
                match commands::match_name(filter, logical.iter().map(String::as_str)) {
                    Match::Found(matched) => vec![matched.to_string()],
                    _ => Vec::new(),
                }
            }
            None => logical,
        };

        let mut detailed = Vec::new();
        for name in names {
            detailed.extend(cached_logical_detailed_locked(
                &slots,
                &name,
                include_disabled,
            ));
        }

        let mut router_names: Vec<String> = detailed
            .iter()
            .map(|d| d.exposed.router_name.clone())
            .collect();
        names::uniquify(&mut router_names);
        for (item, router_name) in detailed.iter_mut().zip(router_names) {
            item.exposed.router_name = router_name;
        }
        detailed
    }

    /// Detailed catalog view for `/mcp` (`include_disabled = false`) and
    /// `/api/tools` (`include_disabled` configurable). Logical servers unify
    /// tools from all providers merged into them; passing a merged provider
    /// explicitly as `server_filter` returns that provider's own tools.
    pub async fn list_all_detailed(
        &self,
        server_filter: Option<&str>,
        include_disabled: bool,
    ) -> Vec<DetailedTool> {
        if let Some(filter) = server_filter.filter(|s| !s.is_empty()) {
            let direct = {
                let slots = self.slots.read().await;
                let all_names: Vec<&str> = slots.keys().map(String::as_str).collect();
                match commands::match_name(filter, all_names) {
                    Match::Found(matched) => active_merge_target(&slots, matched)
                        .map(|target| (matched.to_string(), target)),
                    _ => None,
                }
            };
            if let Some((provider, target)) = direct {
                return self
                    .provider_own_detailed(&provider, &target, include_disabled)
                    .await;
            }
        }

        let pool = self.me.upgrade().expect("the pool lives in an Arc");
        let names = self.matching_logical_servers(server_filter).await;
        let mut set = JoinSet::new();
        for name in names {
            let pool = pool.clone();
            set.spawn(async move {
                let res = pool
                    .collect_logical_detailed(&name, Need::List, false, include_disabled)
                    .await;
                (name, res)
            });
        }
        let mut results = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok(result) = joined {
                results.push(result);
            }
        }
        results.sort_by(|a, b| a.0.cmp(&b.0));

        let mut detailed = Vec::new();
        for (_, res) in results {
            if let Ok(items) = res {
                detailed.extend(items);
            }
        }

        let mut router_names: Vec<String> = detailed
            .iter()
            .map(|d| d.exposed.router_name.clone())
            .collect();
        names::uniquify(&mut router_names);
        for (item, router_name) in detailed.iter_mut().zip(router_names) {
            item.exposed.router_name = router_name;
        }
        detailed
    }

    async fn provider_own_detailed(
        &self,
        provider: &str,
        target: &str,
        include_disabled: bool,
    ) -> Vec<DetailedTool> {
        let Ok(listed) = self.tools_of(provider, Need::List).await else {
            return Vec::new();
        };
        let slots = self.slots.read().await;
        let target_enhance = slots
            .get(target)
            .map(|s| s.enhance.clone())
            .unwrap_or_default();
        let Some(slot) = slots.get(provider) else {
            return Vec::new();
        };
        let raws = raw_tools_from_slot(provider, &listed, slot);
        build_detailed_tools(target, raws, &target_enhance, include_disabled)
    }

    async fn collect_logical_detailed(
        &self,
        target: &str,
        need: Need,
        relist: bool,
        include_disabled: bool,
    ) -> Result<Vec<DetailedTool>> {
        let providers = {
            let slots = self.slots.read().await;
            if !slots.contains_key(target) {
                anyhow::bail!("no server {target}");
            }
            providers_merged_into(&slots, target)
        };

        let pool = self.me.upgrade().expect("the pool lives in an Arc");
        let mut set = JoinSet::new();
        {
            let pool = pool.clone();
            let t = target.to_string();
            set.spawn(async move {
                let res = if relist {
                    pool.relist_held(&t, Some(Instant::now()))
                        .await
                        .map(|l| l.tools)
                } else {
                    pool.tools_of(&t, need).await
                };
                (t, false, true, res)
            });
        }
        for (prov, merge_override) in providers {
            let pool = pool.clone();
            set.spawn(async move {
                let res = if relist {
                    pool.relist_held(&prov, Some(Instant::now()))
                        .await
                        .map(|l| l.tools)
                } else {
                    pool.tools_of(&prov, need).await
                };
                (prov, merge_override, false, res)
            });
        }

        let mut native_res: Option<Result<ListedTools>> = None;
        let mut prov_results: Vec<(String, bool, Result<ListedTools>)> = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok((name, merge_override, is_native, res)) = joined {
                if is_native {
                    native_res = Some(res);
                } else {
                    prov_results.push((name, merge_override, res));
                }
            }
        }
        prov_results.sort_by(|a, b| a.0.cmp(&b.0));

        let mut any_ok = false;
        let mut first_err: Option<anyhow::Error> = None;
        let native_listed = match native_res {
            Some(Ok(l)) => {
                any_ok = true;
                Some(l)
            }
            Some(Err(e)) => {
                if !prov_results.is_empty() {
                    tracing::warn!(
                        server = %target,
                        "native server list failed; continuing with merged providers: {e}"
                    );
                }
                first_err = Some(e);
                None
            }
            None => None,
        };
        let mut ok_providers: Vec<(String, bool, ListedTools)> = Vec::new();
        for (prov, merge_override, res) in prov_results {
            match res {
                Ok(l) => {
                    any_ok = true;
                    ok_providers.push((prov, merge_override, l));
                }
                Err(e) => {
                    tracing::warn!(
                        server = %prov,
                        target = %target,
                        "merged provider tools/list failed: {e}"
                    );
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if !any_ok {
            return Err(first_err.unwrap_or_else(|| anyhow!("no tools listed for {target}")));
        }

        let slots = self.slots.read().await;
        let Some(target_slot) = slots.get(target) else {
            return Ok(Vec::new());
        };
        let target_enhance = target_slot.enhance.clone();
        let mut merged = Vec::new();
        let mut by_name: HashMap<String, usize> = HashMap::new();

        if let Some(listed) = &native_listed {
            for item in raw_tools_from_slot(target, listed, target_slot) {
                let idx = merged.len();
                by_name.insert(item.tool.name.clone(), idx);
                merged.push(item);
            }
        }
        for (prov, merge_override, listed) in &ok_providers {
            let Some(prov_slot) = slots.get(prov) else {
                continue;
            };
            for item in raw_tools_from_slot(prov, listed, prov_slot) {
                match by_name.get(&item.tool.name).copied() {
                    None => {
                        let idx = merged.len();
                        by_name.insert(item.tool.name.clone(), idx);
                        merged.push(item);
                    }
                    Some(idx) if *merge_override => {
                        merged[idx] = item;
                    }
                    Some(_) => {}
                }
            }
        }
        Ok(build_detailed_tools(
            target,
            merged,
            &target_enhance,
            include_disabled,
        ))
    }

    async fn cached_logical_exposed(&self, target: &str) -> Vec<ExposedTool> {
        let slots = self.slots.read().await;
        cached_logical_exposed_locked(&slots, target)
    }

    pub async fn list_report(&self) -> (Vec<ExposedTool>, Vec<(String, String)>) {
        let pool = self.me.upgrade().expect("the pool lives in an Arc");
        let mut set = JoinSet::new();
        for name in self.logical_server_names().await {
            let pool = pool.clone();
            set.spawn(async move {
                let res = pool
                    .collect_logical_detailed(&name, Need::List, false, false)
                    .await;
                (name, res)
            });
        }
        let mut results = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok(result) = joined {
                results.push(result);
            }
        }
        results.sort_by(|a, b| a.0.cmp(&b.0));
        let mut out = Vec::new();
        let mut failed = Vec::new();
        for (name, res) in results {
            match res {
                Ok(detailed) => out.extend(detailed.into_iter().map(|d| d.exposed)),
                Err(e) => {
                    tracing::warn!(server = %name, "tools/list failed: {e}");
                    failed.push((name, e.to_string()));
                }
            }
        }
        disambiguate(&mut out);
        (out, failed)
    }

    pub async fn list_failures(&self) -> Vec<(String, String)> {
        self.list_report().await.1
    }

    pub async fn call(&self, router_name: &str, arguments: Value) -> Result<Value> {
        let outcome = self
            .call_with_options(router_name, arguments, CallOptions::default(), None)
            .await?;
        Ok(outcome.result)
    }

    pub async fn call_with_options(
        &self,
        router_name: &str,
        arguments: Value,
        opts: CallOptions,
        cancel_rx: Option<oneshot::Receiver<()>>,
    ) -> Result<CallOutcome> {
        let (server, tool) = self
            .resolve(router_name)
            .await
            .ok_or_else(|| anyhow!("unknown tool {router_name}: no enabled server lists it"))?;
        self.call_on_with_options(&server, &tool, arguments, opts, cancel_rx)
            .await
    }

    /// Resolve which physical backend (`server` itself or a `mergeInto`
    /// provider) owns `tool` within logical `server`.
    async fn resolve_execution_source(&self, server: &str, tool: &str, need: Need) -> String {
        let providers = {
            let slots = self.slots.read().await;
            providers_merged_into(&slots, server)
        };
        if providers.is_empty() {
            return server.to_string();
        }

        let target_has = self
            .tools_of(server, need)
            .await
            .map(|l| l.tools.iter().any(|t| t.name == tool))
            .unwrap_or(false);
        let mut owner = target_has.then(|| server.to_string());
        for (prov, merge_override) in providers {
            if owner.is_some() && !merge_override {
                continue;
            }
            if let Ok(listed) = self.tools_of(&prov, need).await {
                if listed.tools.iter().any(|t| t.name == tool) {
                    owner = Some(prov);
                }
            }
        }
        owner.unwrap_or_else(|| server.to_string())
    }

    /// Evaluate whether `(server, tool)` is enabled, resolve its effective
    /// annotations, and check whether executing it without confirmation would
    /// be blocked by guard policy. Never invokes `tools/call` on the backend.
    pub async fn evaluate_tool_policy(
        &self,
        server: &str,
        tool: &str,
        confirmed: bool,
    ) -> Result<(EffectiveAnnotations, Option<GuardError>)> {
        let exec_server = self
            .resolve_execution_source(server, tool, Need::List)
            .await;
        let (enhance_cfg, mut cached_tool_spec) = {
            let slots = self.slots.read().await;
            let slot = slots
                .get(server)
                .ok_or_else(|| anyhow!("no server {server}"))?;
            let spec = slots
                .get(&exec_server)
                .and_then(|s| s.listed.as_ref())
                .and_then(|l| l.tools.tools.iter().find(|t| t.name == tool).cloned());
            (slot.enhance.clone(), spec)
        };
        if cached_tool_spec.is_none() && enhance_cfg.guard_destructive {
            let _ = self.lookup(&exec_server, Need::Call).await;
            let slots = self.slots.read().await;
            cached_tool_spec = slots.get(&exec_server).and_then(|slot| {
                slot.listed
                    .as_ref()
                    .and_then(|l| l.tools.tools.iter().find(|t| t.name == tool).cloned())
            });
        }
        if !enhance::is_tool_enabled(&enhance_cfg, tool) {
            return Err(anyhow!("{server} {tool} is disabled by loom policy"));
        }
        let policy = enhance::find_tool_policy(&enhance_cfg, tool);
        let effective = enhance::effective_annotations(cached_tool_spec.as_ref(), policy);
        let guard =
            enhance::check_call_guard(server, tool, &enhance_cfg, policy, &effective, confirmed)
                .err();
        Ok((effective, guard))
    }

    /// Enforce enable and guard policies synchronously, then spawn a
    /// proxy-synthesized async task for `(server, tool)` and return its
    /// `CreateTaskResult`.
    pub async fn start_tool_task_on(
        &self,
        server: &str,
        tool: &str,
        arguments: Value,
        ttl_ms: Option<u64>,
        opts: CallOptions,
    ) -> Result<Value> {
        match self
            .evaluate_tool_policy(server, tool, opts.confirmed)
            .await
        {
            Ok((_, Some(guard_err))) => {
                self.record_metrics(server, 0, true).await;
                self.audit.record(NewTrace {
                    kind: "tool_call".into(),
                    source: opts.source.into(),
                    server: server.to_string(),
                    tool: Some(tool.to_string()),
                    duration_ms: 0,
                    status: "blocked".into(),
                    cached: false,
                    retries: 0,
                    args: Some(arguments),
                    summary: Some(guard_err.to_string()),
                });
                return Err(guard_err.into());
            }
            Err(e) => {
                self.record_metrics(server, 0, true).await;
                self.audit.record(NewTrace {
                    kind: "tool_call".into(),
                    source: opts.source.into(),
                    server: server.to_string(),
                    tool: Some(tool.to_string()),
                    duration_ms: 0,
                    status: "blocked".into(),
                    cached: false,
                    retries: 0,
                    args: Some(arguments),
                    summary: Some(e.to_string()),
                });
                return Err(e);
            }
            Ok((_, None)) => {}
        }
        let pool = self.me.upgrade().ok_or_else(|| anyhow!("pool shut down"))?;
        let audit = self.audit.clone();
        let on_done = Arc::new(move || {
            audit.bump_event();
        });
        let server_task = server.to_string();
        let tool_task = tool.to_string();
        let summary = self
            .tasks
            .spawn(
                server.to_string(),
                tool.to_string(),
                ttl_ms,
                Some(on_done),
                move |cancel_rx| async move {
                    match pool
                        .call_on_with_options(
                            &server_task,
                            &tool_task,
                            arguments,
                            opts,
                            Some(cancel_rx),
                        )
                        .await
                    {
                        Ok(outcome) => Ok(outcome.result),
                        Err(e) => Err(e.to_string()),
                    }
                },
            )
            .await;
        self.audit.bump_event();
        Ok(summary.create_result())
    }

    /// Enforce enable and guard policies synchronously, then spawn a
    /// proxy-synthesized async task for `(server, tool)` and return its
    /// `CreateTaskResult`.
    pub async fn call_tool_async_from_api(
        &self,
        server: &str,
        tool: &str,
        arguments: Value,
        confirmed: bool,
        source: &str,
    ) -> Result<Value> {
        let source_static: &'static str = match source {
            "ui" => "ui",
            "mcp" => "mcp",
            "agent" => "agent",
            _ => "cli",
        };
        let opts = CallOptions {
            confirmed,
            source: source_static,
            protocol_version: protocol::PROTOCOL_VERSION.to_string(),
        };
        self.start_tool_task_on(server, tool, arguments, None, opts)
            .await
    }

    /// Enforce enable and guard policies synchronously, then spawn a
    /// background proxy-synthesized MCP async task for `router_name`.
    pub async fn start_tool_task(
        &self,
        router_name: &str,
        arguments: Value,
        ttl_ms: Option<u64>,
        opts: CallOptions,
    ) -> Result<Value> {
        let (server, tool) = self
            .resolve(router_name)
            .await
            .ok_or_else(|| anyhow!("unknown tool {router_name}: no enabled server lists it"))?;
        self.start_tool_task_on(&server, &tool, arguments, ttl_ms, opts)
            .await
    }

    pub async fn server_tools(&self, server: &str, relist: bool) -> Result<Vec<ExposedTool>> {
        let detailed = self
            .collect_logical_detailed(server, Need::Call, relist, false)
            .await?;
        Ok(detailed.into_iter().map(|d| d.exposed).collect())
    }

    pub async fn call_on(&self, server: &str, tool: &str, arguments: Value) -> Result<Value> {
        let opts = CallOptions {
            source: "cli",
            ..CallOptions::default()
        };
        let outcome = self
            .call_on_with_options(server, tool, arguments, opts, None)
            .await?;
        Ok(outcome.result)
    }

    /// Full enhanced call execution: policy check -> destructive guard ->
    /// default/fixed args injection -> read-only cache -> rate/concurrency
    /// limiter -> safe idempotent retry (routed to the owning physical backend
    /// when `mergeInto` is active) -> structured output normalization ->
    /// metrics & audit log.
    pub async fn call_on_with_options(
        &self,
        server: &str,
        tool: &str,
        arguments: Value,
        opts: CallOptions,
        mut cancel_rx: Option<oneshot::Receiver<()>>,
    ) -> Result<CallOutcome> {
        let started = Instant::now();
        let exec_server = self
            .resolve_execution_source(server, tool, Need::Call)
            .await;
        let (enhance_cfg, limiter, mut cached_tool_spec) = {
            let slots = self.slots.read().await;
            let slot = slots
                .get(server)
                .ok_or_else(|| anyhow!("no server {server}"))?;
            let spec = slots
                .get(&exec_server)
                .and_then(|s| s.listed.as_ref())
                .and_then(|l| l.tools.tools.iter().find(|t| t.name == tool).cloned());
            (slot.enhance.clone(), slot.limiter.clone(), spec)
        };

        // When policies depend on backend ToolAnnotations (destructive guard,
        // read-only cache, or idempotent retries), ensure the owning server's
        // tool metadata has been listed before enforcing or executing on cold
        // start.
        if cached_tool_spec.is_none()
            && (enhance_cfg.guard_destructive
                || enhance_cfg.cache_ttl_secs.is_some()
                || enhance_cfg.max_retries > 0)
        {
            let _ = self.lookup(&exec_server, Need::Call).await;
            let slots = self.slots.read().await;
            cached_tool_spec = slots.get(&exec_server).and_then(|slot| {
                slot.listed
                    .as_ref()
                    .and_then(|l| l.tools.tools.iter().find(|t| t.name == tool).cloned())
            });
        }

        let policy = enhance::find_tool_policy(&enhance_cfg, tool);
        if !enhance::is_tool_enabled(&enhance_cfg, tool) {
            let err_msg = format!("{server} {tool} is disabled by loom policy");
            self.record_metrics(server, 0, true).await;
            self.audit.record(NewTrace {
                kind: "tool_call".into(),
                source: opts.source.into(),
                server: server.to_string(),
                tool: Some(tool.to_string()),
                duration_ms: 0,
                status: "blocked".into(),
                cached: false,
                retries: 0,
                args: Some(arguments),
                summary: Some(err_msg.clone()),
            });
            return Err(anyhow!(err_msg));
        }

        let effective = enhance::effective_annotations(cached_tool_spec.as_ref(), policy);
        if let Err(guard_err) = enhance::check_call_guard(
            server,
            tool,
            &enhance_cfg,
            policy,
            &effective,
            opts.confirmed,
        ) {
            self.record_metrics(server, 0, true).await;
            self.audit.record(NewTrace {
                kind: "tool_call".into(),
                source: opts.source.into(),
                server: server.to_string(),
                tool: Some(tool.to_string()),
                duration_ms: 0,
                status: "blocked".into(),
                cached: false,
                retries: 0,
                args: Some(arguments),
                summary: Some(guard_err.to_string()),
            });
            return Err(guard_err.into());
        }

        let arguments = enhance::apply_tool_args(arguments, policy);

        let cache_ttl = enhance::effective_cache_ttl(&enhance_cfg, policy, &effective);
        if cache_ttl.is_some() {
            if let Some(hit) = self.cache.get(server, tool, &arguments) {
                let normalized = enhance::normalize_tool_result(
                    hit,
                    enhance_cfg.normalize_structured_output,
                    &opts.protocol_version,
                );
                let duration_ms = started.elapsed().as_millis() as u64;
                self.record_metrics(server, duration_ms, false).await;
                self.audit.record(NewTrace {
                    kind: "tool_call".into(),
                    source: opts.source.into(),
                    server: server.to_string(),
                    tool: Some(tool.to_string()),
                    duration_ms,
                    status: "ok".into(),
                    cached: true,
                    retries: 0,
                    args: Some(arguments),
                    summary: Some("cache hit".into()),
                });
                return Ok(CallOutcome {
                    result: normalized,
                    cached: true,
                    retries: 0,
                    duration_ms,
                });
            }
        }

        let _permit = match limiter.acquire(server).await {
            Ok(p) => p,
            Err(why) => {
                let duration_ms = started.elapsed().as_millis() as u64;
                self.record_metrics(server, duration_ms, true).await;
                self.audit.record(NewTrace {
                    kind: "tool_call".into(),
                    source: opts.source.into(),
                    server: server.to_string(),
                    tool: Some(tool.to_string()),
                    duration_ms,
                    status: "blocked".into(),
                    cached: false,
                    retries: 0,
                    args: Some(arguments),
                    summary: Some(why.clone()),
                });
                return Err(anyhow!(why));
            }
        };

        let call_timeout = self.timeout_for_call(server, &exec_server).await;
        let retry_allowed = enhance::can_retry(&enhance_cfg, &effective);
        let max_attempts = if retry_allowed {
            1 + enhance_cfg.max_retries as usize
        } else {
            1
        };
        let mut retries: u8 = 0;
        let mut last_result = None;
        if cancel_rx.as_mut().is_some_and(|rx| rx.try_recv().is_ok()) {
            last_result = Some(Err(CancelledError {
                server: server.to_string(),
                operation: tool.to_string(),
            }
            .into()));
        } else {
            for attempt in 0..max_attempts {
                let mut cancel_for_attempt = cancel_rx.take();
                let args_clone = arguments.clone();
                let exec_ref = exec_server.as_str();
                let attempt_res = self
                    .with_server_once(exec_ref, |_, _| {
                        let args = args_clone.clone();
                        let rx = cancel_for_attempt.take();
                        async move {
                            self.call_checked_cancellable(
                                server,
                                exec_ref,
                                tool,
                                args,
                                call_timeout,
                                rx,
                            )
                            .await
                        }
                    })
                    .await;
                match attempt_res {
                    Ok(val) => {
                        last_result = Some(Ok(val));
                        break;
                    }
                    Err(e)
                        if retry_allowed
                            && attempt + 1 < max_attempts
                            && enhance::is_retryable_error(&e) =>
                    {
                        retries = retries.saturating_add(1);
                        let backoff = Duration::from_millis(100 * (1u64 << attempt.min(4)));
                        tokio::time::sleep(backoff).await;
                    }
                    Err(e) => {
                        last_result = Some(Err(e));
                        break;
                    }
                }
            }
        }

        let duration_ms = started.elapsed().as_millis() as u64;
        match last_result.unwrap_or_else(|| Err(anyhow!("no call attempt ran"))) {
            Ok(raw_result) => {
                // Re-read tool spec in case call_checked listed the server
                // for the very first time and discovered annotations/guards.
                let fresh_spec = {
                    let slots = self.slots.read().await;
                    slots.get(&exec_server).and_then(|s| {
                        s.listed
                            .as_ref()
                            .and_then(|l| l.tools.tools.iter().find(|t| t.name == tool).cloned())
                    })
                };
                let fresh_eff = enhance::effective_annotations(fresh_spec.as_ref(), policy);
                let fresh_ttl = enhance::effective_cache_ttl(&enhance_cfg, policy, &fresh_eff);
                let is_error = raw_result
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !is_error {
                    if let Some(ttl) = fresh_ttl {
                        self.cache
                            .put(server, tool, &arguments, raw_result.clone(), ttl);
                    }
                }
                let normalized = enhance::normalize_tool_result(
                    raw_result,
                    enhance_cfg.normalize_structured_output,
                    &opts.protocol_version,
                );
                self.record_metrics(server, duration_ms, is_error).await;
                if exec_server != server {
                    self.record_metrics(&exec_server, duration_ms, is_error)
                        .await;
                }
                self.audit.record(NewTrace {
                    kind: "tool_call".into(),
                    source: opts.source.into(),
                    server: server.to_string(),
                    tool: Some(tool.to_string()),
                    duration_ms,
                    status: if is_error { "tool_error" } else { "ok" }.into(),
                    cached: false,
                    retries,
                    args: Some(arguments),
                    summary: if is_error {
                        first_text(&normalized)
                    } else if exec_server != server {
                        Some(format!("via {exec_server}"))
                    } else {
                        None
                    },
                });
                Ok(CallOutcome {
                    result: normalized,
                    cached: false,
                    retries,
                    duration_ms,
                })
            }
            Err(e) => {
                self.record_metrics(server, duration_ms, true).await;
                if exec_server != server {
                    self.record_metrics(&exec_server, duration_ms, true).await;
                }
                self.audit.record(NewTrace {
                    kind: "tool_call".into(),
                    source: opts.source.into(),
                    server: server.to_string(),
                    tool: Some(tool.to_string()),
                    duration_ms,
                    status: "error".into(),
                    cached: false,
                    retries,
                    args: Some(arguments),
                    summary: Some(e.to_string()),
                });
                Err(e)
            }
        }
    }

    async fn record_metrics(&self, server: &str, duration_ms: u64, is_err: bool) {
        let mut slots = self.slots.write().await;
        if let Some(slot) = slots.get_mut(server) {
            slot.calls_total = slot.calls_total.saturating_add(1);
            slot.total_latency_ms = slot.total_latency_ms.saturating_add(duration_ms);
            if is_err {
                slot.errors_total = slot.errors_total.saturating_add(1);
            }
        }
    }

    async fn call_checked_cancellable(
        &self,
        exposed_server: &str,
        exec_server: &str,
        tool: &str,
        arguments: Value,
        timeout: Duration,
        cancel_rx: Option<oneshot::Receiver<()>>,
    ) -> Result<Value> {
        let started = Instant::now();
        let used = match self.lookup(exec_server, Need::Call).await {
            Ok(used) => Some(used),
            Err(e) => {
                tracing::warn!(server = %exec_server, "tools/list before the call failed: {e}");
                None
            }
        };
        let conn = self.connect(exec_server).await?;
        let outcome = conn
            .call_tool_with_context(exposed_server, tool, arguments, timeout, cancel_rx)
            .await;
        let Some(used) = used else { return outcome };
        if !rejected(&outcome) || used.at >= started || used.at.elapsed() < EXPLAIN_MIN_AGE {
            return outcome;
        }
        let Ok(fresh) = self.relist(exec_server, Some(used.at)).await else {
            return outcome;
        };
        let before = used.tools.tools.iter().find(|t| t.name == tool);
        let after = fresh.tools.tools.iter().find(|t| t.name == tool);
        if before.map(Tool::key) == after.map(Tool::key) {
            return outcome;
        }
        let changed_at = {
            let slots = self.slots.read().await;
            slots.get(exec_server).and_then(|s| s.changed_at)
        };
        let none = empty_tool(tool);
        let mut note = json!(schema_diff::diff(
            before.unwrap_or(&none),
            after.unwrap_or(&none)
        ));
        note["server"] = json!(exposed_server);
        note["tool"] = json!(tool);
        note["listed"] = json!(after.is_some());
        note["changedAt"] = json!(changed_at
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs()));
        Ok(with_schema_note(outcome, note))
    }

    /// Aggregate `resources/list` across every enabled server and update the
    /// URI -> server routing table.
    pub async fn list_resources(&self) -> Vec<Value> {
        self.collect_resources(None, false).await
    }

    /// List resources for the Control API, optionally filtered to one server,
    /// tagging each entry with its owning `server`.
    pub async fn list_resources_for(&self, server: Option<&str>) -> Vec<Value> {
        self.collect_resources(server, true).await
    }

    async fn collect_resources(
        &self,
        server_filter: Option<&str>,
        include_server: bool,
    ) -> Vec<Value> {
        let pool = self.me.upgrade().expect("pool lives in an Arc");
        let targets = self
            .matching_physical_servers_for_logical(server_filter)
            .await;
        let mut set = JoinSet::new();
        for (physical, logical) in targets {
            let pool = pool.clone();
            set.spawn(async move {
                let res = pool
                    .with_server(&physical, true, |conn, timeout| async move {
                        conn.list_resources(timeout).await
                    })
                    .await;
                (physical, logical, res)
            });
        }
        let mut results = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok(r) = joined {
                results.push(r);
            }
        }
        results.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let mut out = Vec::new();
        let mut uri_map = self.resource_uris.write().await;
        for (physical, logical, res) in results {
            if let Ok(items) = res {
                for mut item in items {
                    if let Some(uri) = item.get("uri").and_then(Value::as_str) {
                        uri_map.insert(uri.to_string(), physical.clone());
                    }
                    if include_server {
                        if let Some(obj) = item.as_object_mut() {
                            obj.insert("server".into(), Value::String(logical.clone()));
                            if physical != logical {
                                obj.insert("originSource".into(), Value::String(physical.clone()));
                            }
                        }
                    }
                    out.push(item);
                }
            }
        }
        out
    }

    pub async fn list_resource_templates(&self) -> Vec<Value> {
        self.collect_resource_templates(None, false).await
    }

    /// List resource templates for the Control API, optionally filtered to one
    /// server, tagging each entry with its owning `server`.
    pub async fn list_resource_templates_for(&self, server: Option<&str>) -> Vec<Value> {
        self.collect_resource_templates(server, true).await
    }

    async fn collect_resource_templates(
        &self,
        server_filter: Option<&str>,
        include_server: bool,
    ) -> Vec<Value> {
        let pool = self.me.upgrade().expect("pool lives in an Arc");
        let targets = self
            .matching_physical_servers_for_logical(server_filter)
            .await;
        let mut set = JoinSet::new();
        for (physical, logical) in targets {
            let pool = pool.clone();
            set.spawn(async move {
                let res = pool
                    .with_server(&physical, true, |conn, timeout| async move {
                        conn.list_resource_templates(timeout).await
                    })
                    .await;
                (physical, logical, res)
            });
        }
        let mut results = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok(r) = joined {
                results.push(r);
            }
        }
        results.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let mut out = Vec::new();
        let mut uri_map = self.resource_uris.write().await;
        for (physical, logical, res) in results {
            if let Ok(items) = res {
                for mut item in items {
                    if let Some(tpl) = item.get("uriTemplate").and_then(Value::as_str) {
                        uri_map.insert(tpl.to_string(), physical.clone());
                    }
                    if include_server {
                        if let Some(obj) = item.as_object_mut() {
                            obj.insert("server".into(), Value::String(logical.clone()));
                            if physical != logical {
                                obj.insert("originSource".into(), Value::String(physical.clone()));
                            }
                        }
                    }
                    out.push(item);
                }
            }
        }
        out
    }

    pub async fn read_resource(&self, uri: &str) -> Result<Value> {
        self.read_resource_traced(uri, None, "mcp").await
    }

    /// Read a resource URI, optionally pinned to `server`, recording an audit
    /// trace tagged with `source`.
    pub async fn read_resource_traced(
        &self,
        uri: &str,
        server: Option<&str>,
        source: &str,
    ) -> Result<Value> {
        let started = Instant::now();
        if let Some(explicit) = server.filter(|s| !s.is_empty()) {
            let resolved = self.resolve_enabled_server(explicit).await?;
            let candidates = {
                let slots = self.slots.read().await;
                let mut list = vec![resolved.clone()];
                for (prov, _) in providers_merged_into(&slots, &resolved) {
                    list.push(prov);
                }
                list
            };
            let known_owner = self
                .resource_uris
                .read()
                .await
                .get(uri)
                .cloned()
                .filter(|owner| candidates.contains(owner));
            let order: Vec<String> = match known_owner {
                Some(owner) => std::iter::once(owner.clone())
                    .chain(candidates.into_iter().filter(|c| c != &owner))
                    .collect(),
                None => candidates,
            };
            let mut last_err = anyhow!("no server owns resource {uri}");
            for physical in order {
                let uri_owned = uri.to_string();
                match self
                    .with_server(&physical, true, |conn, timeout| {
                        let u = uri_owned.clone();
                        async move { conn.read_resource(&u, timeout).await }
                    })
                    .await
                {
                    Ok(val) => {
                        self.resource_uris
                            .write()
                            .await
                            .insert(uri.to_string(), physical);
                        self.audit.record(NewTrace {
                            kind: "resource_read".into(),
                            source: source.to_string(),
                            server: resolved,
                            tool: Some(uri.to_string()),
                            duration_ms: started.elapsed().as_millis() as u64,
                            status: "ok".into(),
                            cached: false,
                            retries: 0,
                            args: None,
                            summary: None,
                        });
                        return Ok(val);
                    }
                    Err(e) => last_err = e,
                }
            }
            self.audit.record(NewTrace {
                kind: "resource_read".into(),
                source: source.to_string(),
                server: resolved,
                tool: Some(uri.to_string()),
                duration_ms: started.elapsed().as_millis() as u64,
                status: "error".into(),
                cached: false,
                retries: 0,
                args: None,
                summary: Some(last_err.to_string()),
            });
            return Err(last_err);
        }

        let mut owner = self.resource_uris.read().await.get(uri).cloned();
        if owner.is_none() {
            let _ = self.list_resources().await;
            owner = self.resource_uris.read().await.get(uri).cloned();
        }
        let server = match owner {
            Some(s) => s,
            None => {
                // Fall back to trying enabled servers if the URI comes from a template.
                let names = self.server_names().await;
                let mut last_err = anyhow!("no server owns resource {uri}");
                for name in names {
                    let uri_owned = uri.to_string();
                    match self
                        .with_server(&name, true, |conn, timeout| {
                            let u = uri_owned.clone();
                            async move { conn.read_resource(&u, timeout).await }
                        })
                        .await
                    {
                        Ok(val) => {
                            self.resource_uris
                                .write()
                                .await
                                .insert(uri.to_string(), name.clone());
                            self.audit.record(NewTrace {
                                kind: "resource_read".into(),
                                source: source.to_string(),
                                server: name,
                                tool: Some(uri.to_string()),
                                duration_ms: started.elapsed().as_millis() as u64,
                                status: "ok".into(),
                                cached: false,
                                retries: 0,
                                args: None,
                                summary: None,
                            });
                            return Ok(val);
                        }
                        Err(e) => last_err = e,
                    }
                }
                return Err(last_err);
            }
        };
        let uri_owned = uri.to_string();
        let res = self
            .with_server(&server, true, |conn, timeout| {
                let u = uri_owned.clone();
                async move { conn.read_resource(&u, timeout).await }
            })
            .await;
        self.audit.record(NewTrace {
            kind: "resource_read".into(),
            source: source.to_string(),
            server,
            tool: Some(uri.to_string()),
            duration_ms: started.elapsed().as_millis() as u64,
            status: if res.is_ok() { "ok" } else { "error" }.into(),
            cached: false,
            retries: 0,
            args: None,
            summary: res.as_ref().err().map(ToString::to_string),
        });
        res
    }

    /// Aggregate `prompts/list` across enabled servers, namespacing each
    /// prompt as `<server>__<prompt>`.
    pub async fn list_prompts(&self) -> Vec<Value> {
        self.collect_prompts(None, false).await
    }

    /// List prompts for the Control API, optionally filtered to one server,
    /// preserving backend `name` while adding `server` and `routerName`.
    pub async fn list_prompts_for(&self, server: Option<&str>) -> Vec<Value> {
        self.collect_prompts(server, true).await
    }

    async fn collect_prompts(
        &self,
        server_filter: Option<&str>,
        control_format: bool,
    ) -> Vec<Value> {
        let pool = self.me.upgrade().expect("pool lives in an Arc");
        let targets = self
            .matching_physical_servers_for_logical(server_filter)
            .await;
        let mut set = JoinSet::new();
        for (physical, logical) in targets {
            let pool = pool.clone();
            let merge_override = {
                let slots = self.slots.read().await;
                slots.get(&physical).is_some_and(|s| s.cfg.merge_override)
            };
            set.spawn(async move {
                let res = pool
                    .with_server(&physical, true, |conn, timeout| async move {
                        conn.list_prompts(timeout).await
                    })
                    .await;
                (physical, logical, merge_override, res)
            });
        }
        let mut results = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok(r) = joined {
                results.push(r);
            }
        }
        results.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| (a.0 != a.1).cmp(&(b.0 != b.1)))
                .then_with(|| a.0.cmp(&b.0))
        });

        let mut out: Vec<Value> = Vec::new();
        let mut index: HashMap<(String, String), usize> = HashMap::new();
        for (physical, logical, merge_override, res) in results {
            if let Ok(items) = res {
                for mut item in items {
                    let Some(prompt_name) =
                        item.get("name").and_then(Value::as_str).map(str::to_string)
                    else {
                        continue;
                    };
                    let router_name = names::router_name(&logical, &prompt_name);
                    if let Some(obj) = item.as_object_mut() {
                        if control_format {
                            obj.insert("server".into(), Value::String(logical.clone()));
                            obj.insert("routerName".into(), Value::String(router_name));
                            if physical != logical {
                                obj.insert("originSource".into(), Value::String(physical.clone()));
                            }
                        } else {
                            obj.insert("name".into(), Value::String(router_name));
                        }
                    }
                    let key = (logical.clone(), prompt_name);
                    match index.get(&key).copied() {
                        None => {
                            let idx = out.len();
                            index.insert(key, idx);
                            out.push(item);
                        }
                        Some(idx) if merge_override => {
                            out[idx] = item;
                        }
                        Some(_) => {}
                    }
                }
            }
        }
        out
    }

    pub async fn get_prompt(&self, router_name: &str, arguments: Option<Value>) -> Result<Value> {
        let names_list = self.logical_server_names().await;
        let refs: Vec<&str> = names_list.iter().map(String::as_str).collect();
        let (server, prompt) = names::split(router_name, &refs)
            .ok_or_else(|| anyhow!("unknown prompt {router_name}"))?;
        let server = server.to_string();
        self.get_prompt_traced(&server, &prompt, arguments, "mcp")
            .await
    }

    /// Fetch a prompt from `server` by backend `name` (routing to a merged
    /// provider when it owns `name`), recording an audit trace tagged with
    /// `source`.
    pub async fn get_prompt_traced(
        &self,
        server: &str,
        name: &str,
        arguments: Option<Value>,
        source: &str,
    ) -> Result<Value> {
        let started = Instant::now();
        let resolved = self.resolve_enabled_server(server).await?;
        let providers = {
            let slots = self.slots.read().await;
            providers_merged_into(&slots, &resolved)
        };
        let mut candidates = Vec::new();
        for (prov, override_flag) in providers.iter().rev() {
            if *override_flag {
                candidates.push(prov.clone());
            }
        }
        candidates.push(resolved.clone());
        for (prov, override_flag) in &providers {
            if !*override_flag {
                candidates.push(prov.clone());
            }
        }

        let mut last_err = anyhow!("no server provides prompt {name}");
        for physical in candidates {
            let prompt_name = name.to_string();
            let args_clone = arguments.clone();
            match self
                .with_server(&physical, true, |conn, timeout| {
                    let p = prompt_name.clone();
                    let a = args_clone.clone();
                    async move { conn.get_prompt(&p, a, timeout).await }
                })
                .await
            {
                Ok(val) => {
                    self.audit.record(NewTrace {
                        kind: "prompt_get".into(),
                        source: source.to_string(),
                        server: resolved,
                        tool: Some(name.to_string()),
                        duration_ms: started.elapsed().as_millis() as u64,
                        status: "ok".into(),
                        cached: false,
                        retries: 0,
                        args: arguments,
                        summary: None,
                    });
                    return Ok(val);
                }
                Err(e) => last_err = e,
            }
        }
        self.audit.record(NewTrace {
            kind: "prompt_get".into(),
            source: source.to_string(),
            server: resolved,
            tool: Some(name.to_string()),
            duration_ms: started.elapsed().as_millis() as u64,
            status: "error".into(),
            cached: false,
            retries: 0,
            args: arguments,
            summary: Some(last_err.to_string()),
        });
        Err(last_err)
    }

    async fn matching_logical_servers(&self, server_filter: Option<&str>) -> Vec<String> {
        let names = self.logical_server_names().await;
        let Some(filter) = server_filter.filter(|s| !s.is_empty()) else {
            return names;
        };
        match commands::match_name(filter, names.iter().map(String::as_str)) {
            Match::Found(matched) => vec![matched.to_string()],
            _ => Vec::new(),
        }
    }

    async fn matching_physical_servers_for_logical(
        &self,
        server_filter: Option<&str>,
    ) -> Vec<(String, String)> {
        let logicals = self.matching_logical_servers(server_filter).await;
        let slots = self.slots.read().await;
        let mut out = Vec::new();
        for logical in logicals {
            out.push((logical.clone(), logical.clone()));
            for (prov, _) in providers_merged_into(&slots, &logical) {
                out.push((prov, logical.clone()));
            }
        }
        out
    }

    async fn resolve_enabled_server(&self, typed: &str) -> Result<String> {
        let names = self.server_names().await;
        match commands::match_name(typed, names.iter().map(String::as_str)) {
            Match::Found(matched) => Ok(matched.to_string()),
            Match::Ambiguous(both) => Err(anyhow!("{typed} could be {}", both.join(" or "))),
            Match::None => Err(anyhow!("no server {typed}")),
        }
    }

    pub async fn complete(&self, mut params: Value) -> Result<Value> {
        let ref_type = params
            .get("ref")
            .and_then(|r| r.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let target_server = match ref_type {
            "ref/prompt" => {
                let router_name = params
                    .get("ref")
                    .and_then(|r| r.get("name"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("completion ref/prompt missing name"))?
                    .to_string();
                let names_list = self.server_names().await;
                let refs: Vec<&str> = names_list.iter().map(String::as_str).collect();
                let (server, prompt) = names::split(&router_name, &refs)
                    .ok_or_else(|| anyhow!("unknown prompt {router_name}"))?;
                if let Some(ref_obj) = params.get_mut("ref").and_then(Value::as_object_mut) {
                    ref_obj.insert("name".into(), Value::String(prompt));
                }
                server.to_string()
            }
            "ref/resource" => {
                let uri = params
                    .get("ref")
                    .and_then(|r| r.get("uri"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("completion ref/resource missing uri"))?;
                let found = self.resource_uris.read().await.get(uri).cloned();
                match found {
                    Some(s) => s,
                    None => {
                        let _ = self.list_resources().await;
                        let _ = self.list_resource_templates().await;
                        self.resource_uris
                            .read()
                            .await
                            .get(uri)
                            .cloned()
                            .ok_or_else(|| anyhow!("no server owns resource {uri}"))?
                    }
                }
            }
            other => anyhow::bail!("unsupported completion ref type {other}"),
        };
        self.with_server(&target_server, true, |conn, timeout| {
            let p = params.clone();
            async move { conn.complete(p, timeout).await }
        })
        .await
    }

    /// Snapshot of every configured server (enabled and disabled) combining
    /// `loom.json`, runtime slot state, SQLite auth state, stats, and
    /// active enhancement labels.
    pub async fn server_snapshots(&self, cfg: &Config) -> Vec<ServerSnapshot> {
        let auths = Store::open(&self.store_path)
            .and_then(|s| s.statuses())
            .unwrap_or_default();
        let slots = self.slots.read().await;
        let mut out = Vec::with_capacity(cfg.servers.len());
        for server in &cfg.servers {
            let enhance = cfg.enhance_for(&server.name);
            let slot = slots.get(&server.name);
            let status = if !server.enabled {
                "disabled"
            } else if let Some(s) = slot {
                if s.failed.is_some() {
                    "error"
                } else if s.conn.as_ref().is_some_and(|c| !c.is_closed()) {
                    "connected"
                } else {
                    "idle"
                }
            } else {
                "idle"
            };
            let mut merged_sources: Vec<String> = cfg
                .servers
                .iter()
                .filter(|other| other.enabled && other.merge_target() == Some(server.name.as_str()))
                .map(|other| other.name.clone())
                .collect();
            merged_sources.sort();
            let tool_count = if !merged_sources.is_empty() && server.enabled {
                cached_logical_exposed_locked(&slots, &server.name).len()
            } else {
                slot.and_then(|s| s.listed.as_ref())
                    .map(|l| expose_filtered(&server.name, &l.tools, &enhance).len())
                    .unwrap_or(0)
            };
            let last_error = slot
                .and_then(|s| s.failed.as_ref())
                .map(|f| f.reason.clone());
            let last_changed_at = slot.and_then(|s| s.changed_at).and_then(system_time_ms);
            let stats = slot
                .map(|s| ServerStats {
                    calls: s.calls_total,
                    errors: s.errors_total,
                    avg_latency_ms: if s.calls_total > 0 {
                        s.total_latency_ms / s.calls_total
                    } else {
                        0
                    },
                })
                .unwrap_or_default();
            let has_auth_hdr = server
                .headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("authorization"));
            let auth = match auths.iter().find(|a| a.name == server.name) {
                Some(rec) if rec.auth == "needed" && has_auth_hdr => AuthSummary {
                    state: "signed-in".into(),
                    expires_at: rec.expires_at,
                    error: rec.error.clone(),
                },
                Some(rec) => AuthSummary {
                    state: rec.auth.clone(),
                    expires_at: rec.expires_at,
                    error: rec.error.clone(),
                },
                None if server.url.is_some() => AuthSummary {
                    state: if has_auth_hdr { "signed-in" } else { "needed" }.into(),
                    expires_at: None,
                    error: None,
                },
                None => AuthSummary {
                    state: "none".into(),
                    expires_at: None,
                    error: None,
                },
            };
            let active = enhance::active_enhancements(server, &enhance, merged_sources.len());
            let transport = match server.resolved_transport() {
                Transport::Stdio => "stdio",
                Transport::Http => "http",
                Transport::Sse => "sse",
                Transport::Cli => "cli",
            };
            out.push(ServerSnapshot {
                name: server.name.clone(),
                enabled: server.enabled,
                transport: transport.into(),
                command: server.command.clone(),
                args: server.args.clone(),
                manifest_args: server.manifest_args.clone(),
                call_args: server.call_args.clone(),
                cwd: server.cwd.clone(),
                url: server.url.clone(),
                about: server.about.clone(),
                merge_into: server.merge_into.clone(),
                merge_override: server.merge_override,
                merged_sources,
                has_headers: !server.headers.is_empty(),
                env_keys: server.env.keys().cloned().collect(),
                status: status.into(),
                tool_count,
                last_error,
                last_changed_at,
                auth,
                stats,
                call_secs: enhance.call_secs,
                poll_secs: enhance.poll_secs,
                enhance,
                active_enhancements: active,
            });
        }
        out
    }

    /// Sync thin shims on disk using already-cached tool lists (never dialing
    /// unstarted servers). When `prune_when_off` is true, switching to
    /// `ShimMode::Off` prunes any stale `# loom-managed-shim` scripts.
    async fn sync_shims_from_cache(&self, prune_when_off: bool) {
        let mode = *self.shim_mode.read().await;
        if mode == ShimMode::Off && !prune_when_off {
            return;
        }
        let dir = self.shims_dir.read().await.clone();
        let (servers, tools) = if mode == ShimMode::Off {
            (Vec::new(), Vec::new())
        } else {
            self.cached_servers_and_tools().await
        };
        let bin = shims::resolve_loom_bin();
        let dir_for_log = dir.clone();
        match tokio::task::spawn_blocking(move || shims::sync(&dir, &bin, &servers, &tools, mode))
            .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                tracing::warn!("could not sync shims in {}: {e}", dir_for_log.display());
            }
            Err(e) => {
                tracing::warn!("shim sync task failed: {e}");
            }
        }
    }

    /// Read current shim plan without dialing unstarted servers.
    pub async fn shims_report(&self) -> ShimsReport {
        let dir = self.shims_dir.read().await.clone();
        let mode = *self.shim_mode.read().await;
        let (servers, tools) = self.cached_servers_and_tools().await;
        let shims = shims::plan(&servers, &tools, mode);
        ShimsReport {
            dir: dir.display().to_string(),
            auto_shims: mode != ShimMode::Off,
            shim_mode: mode,
            path_export: shims::path_export(&dir),
            shims,
        }
    }

    /// Force-sync thin shims on disk according to the active [`ShimMode`],
    /// pruning any stale `# loom-managed-shim` scripts.
    pub async fn sync_shims_now(&self) -> Result<ShimsReport> {
        let dir = self.shims_dir.read().await.clone();
        let mode = *self.shim_mode.read().await;
        let servers = self.logical_server_names().await;
        let tools = if mode == ShimMode::All {
            self.list_all().await
        } else {
            Vec::new()
        };
        let bin = shims::resolve_loom_bin();
        let shims = shims::sync(&dir, &bin, &servers, &tools, mode)?;
        self.audit.bump_event();
        Ok(ShimsReport {
            dir: dir.display().to_string(),
            auto_shims: mode != ShimMode::Off,
            shim_mode: mode,
            path_export: shims::path_export(&dir),
            shims,
        })
    }

    async fn cached_servers_and_tools(&self) -> (Vec<String>, Vec<ExposedTool>) {
        let slots = self.slots.read().await;
        let servers = logical_names_locked(&slots);
        let mut tools = Vec::new();
        for name in &servers {
            tools.extend(cached_logical_exposed_locked(&slots, name));
        }
        disambiguate(&mut tools);
        (servers, tools)
    }

    async fn with_server_once<F, Fut, T>(&self, name: &str, f: F) -> Result<T>
    where
        F: FnMut(Arc<Connection>, Duration) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        self.with_server(name, false, f).await
    }

    async fn with_server<F, Fut, T>(&self, name: &str, retry: bool, mut f: F) -> Result<T>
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
        let timeout = self.timeout_for(name).await;
        let result = async {
            let conn = self.connect(name).await?;
            match f(conn, timeout).await {
                Err(e) if stale_token(&e) => {
                    if self.refresh_after_rejection(name).await.is_err() || !retry {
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
        let names_list = self.logical_server_names().await;
        {
            let slots = self.slots.read().await;
            let mut exposed = Vec::new();
            let mut uncached = false;
            for name in &names_list {
                let Some(slot) = slots.get(name) else {
                    continue;
                };
                if slot.listed.is_none()
                    || providers_merged_into(&slots, name)
                        .iter()
                        .any(|(p, _)| slots.get(p).is_some_and(|s| s.listed.is_none()))
                {
                    uncached = true;
                }
                exposed.extend(cached_logical_exposed_locked(&slots, name));
            }
            if !uncached {
                if let Some(found) = tool_named(&exposed, router_name) {
                    return Some(found);
                }
            }
            // Check configured tool aliases even before the server is listed.
            let refs: Vec<&str> = names_list.iter().map(|s| s.as_str()).collect();
            if let Some((server, suffix)) = names::split(router_name, &refs) {
                if let Some(slot) = slots.get(server) {
                    for (backend_tool, policy) in &slot.enhance.tools {
                        if policy.alias.as_deref() == Some(suffix.as_str()) {
                            return Some((server.to_string(), backend_tool.clone()));
                        }
                    }
                }
            }
        }
        let refs: Vec<&str> = names_list.iter().map(|s| s.as_str()).collect();
        if let Some((server, tool)) = names::split(router_name, &refs) {
            return Some((server.to_string(), tool));
        }
        for name in names_list {
            if let Ok(detailed) = self
                .collect_logical_detailed(&name, Need::List, false, false)
                .await
            {
                let exposed: Vec<ExposedTool> = detailed.into_iter().map(|d| d.exposed).collect();
                if let Some((server, tool)) = tool_named(&exposed, router_name) {
                    return Some((server, tool));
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

    /// Logical enabled servers and their descriptions (excludes providers
    /// merged into another enabled server via `mergeInto`).
    pub async fn server_abouts(&self) -> Vec<(String, Option<String>)> {
        let slots = self.slots.read().await;
        let logical = logical_names_locked(&slots);
        logical
            .into_iter()
            .filter_map(|name| slots.get(&name).map(|s| (name, s.cfg.about.clone())))
            .collect()
    }

    pub async fn shutdown(&self) {
        {
            let mut pollers = self.pollers.lock().await;
            for (_, handle) in pollers.drain() {
                handle.abort();
            }
        }
        let mut slots = self.slots.write().await;
        for (_, slot) in slots.drain() {
            if let Some(conn) = slot.conn {
                conn.shutdown().await;
            }
        }
    }
}

fn fresh_slot(cfg: ServerConfig, enhance: ServerEnhanceConfig) -> Slot {
    let limiter = Arc::new(ServerLimiter::from_config(&enhance));
    Slot {
        cfg,
        enhance,
        limiter,
        conn: None,
        listed: None,
        previous: None,
        changed_at: None,
        failed: None,
        relist: Arc::new(Mutex::new(())),
        busy: 0,
        idle_since: None,
        calls_total: 0,
        errors_total: 0,
        total_latency_ms: 0,
    }
}

fn empty_tool(name: &str) -> Tool {
    Tool {
        name: name.to_string(),
        title: None,
        description: None,
        input_schema: None,
        output_schema: None,
        annotations: None,
        meta: None,
    }
}

fn system_time_ms(t: SystemTime) -> Option<u64> {
    t.duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as u64)
}

fn first_text(result: &Value) -> Option<String> {
    result
        .get("content")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|item| {
            (item.get("type").and_then(Value::as_str) == Some("text"))
                .then(|| item.get("text").and_then(Value::as_str).map(str::to_string))?
        })
}

fn same_backend(a: &ServerConfig, b: &ServerConfig) -> bool {
    a.command == b.command
        && a.args == b.args
        && a.manifest_args == b.manifest_args
        && a.call_args == b.call_args
        && a.cwd == b.cwd
        && a.url == b.url
        && a.resolved_transport() == b.resolved_transport()
}

struct MergedRawTool {
    origin_source: String,
    tool: Tool,
    icons: Option<Value>,
    changed_at: Option<u64>,
    previous_diff: Option<SchemaDiff>,
}

fn active_merge_target(slots: &HashMap<String, Slot>, name: &str) -> Option<String> {
    slots
        .get(name)?
        .cfg
        .merge_target()
        .filter(|target| *target != name && slots.contains_key(*target))
        .map(str::to_string)
}

fn providers_merged_into(slots: &HashMap<String, Slot>, target: &str) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = slots
        .iter()
        .filter(|(name, slot)| name.as_str() != target && slot.cfg.merge_target() == Some(target))
        .map(|(name, slot)| (name.clone(), slot.cfg.merge_override))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn logical_names_locked(slots: &HashMap<String, Slot>) -> Vec<String> {
    let mut names: Vec<String> = slots
        .keys()
        .filter(|name| active_merge_target(slots, name).is_none())
        .cloned()
        .collect();
    names.sort();
    names
}

fn raw_tools_from_slot(source: &str, listed: &ListedTools, slot: &Slot) -> Vec<MergedRawTool> {
    let changed_at = slot.changed_at.and_then(system_time_ms);
    listed
        .tools
        .iter()
        .map(|raw| {
            let previous_diff = slot.previous.as_ref().and_then(|prev| {
                let old = prev.tools.iter().find(|t| t.name == raw.name);
                let diff = match old {
                    Some(old) => schema_diff::diff(old, raw),
                    None => schema_diff::diff(&empty_tool(&raw.name), raw),
                };
                (!diff.is_empty()).then_some(diff)
            });
            MergedRawTool {
                origin_source: source.to_string(),
                tool: raw.clone(),
                icons: listed.icons.get(&raw.name).cloned(),
                changed_at,
                previous_diff,
            }
        })
        .collect()
}

fn build_detailed_tools(
    server: &str,
    raws: Vec<MergedRawTool>,
    enhance: &ServerEnhanceConfig,
    include_disabled: bool,
) -> Vec<DetailedTool> {
    let mut detailed = Vec::new();
    for item in raws {
        let policy = enhance::find_tool_policy(enhance, &item.tool.name).cloned();
        let enabled = enhance::is_tool_enabled(enhance, &item.tool.name);
        if !include_disabled && !enabled {
            continue;
        }
        let exposed = enhance::apply_tool_overlay_from(
            server,
            &item.origin_source,
            &item.tool,
            policy.as_ref(),
        );
        let effective_annotations =
            enhance::effective_annotations(Some(&item.tool), policy.as_ref());
        let require_confirm = enhance::check_call_guard(
            server,
            &item.tool.name,
            enhance,
            policy.as_ref(),
            &effective_annotations,
            false,
        )
        .is_err();
        detailed.push(DetailedTool {
            exposed,
            origin_source: item.origin_source,
            policy,
            effective_annotations,
            upstream_icons: item.icons,
            enabled,
            require_confirm,
            changed_at: item.changed_at,
            previous_diff: item.previous_diff,
        });
    }
    detailed
}

fn cached_logical_detailed_locked(
    slots: &HashMap<String, Slot>,
    target: &str,
    include_disabled: bool,
) -> Vec<DetailedTool> {
    let Some(target_slot) = slots.get(target) else {
        return Vec::new();
    };
    let mut merged = Vec::new();
    let mut by_name: HashMap<String, usize> = HashMap::new();
    if let Some(listed) = &target_slot.listed {
        for item in raw_tools_from_slot(target, &listed.tools, target_slot) {
            let idx = merged.len();
            by_name.insert(item.tool.name.clone(), idx);
            merged.push(item);
        }
    }
    for (prov, merge_override) in providers_merged_into(slots, target) {
        let Some(prov_slot) = slots.get(&prov) else {
            continue;
        };
        let Some(listed) = &prov_slot.listed else {
            continue;
        };
        for item in raw_tools_from_slot(&prov, &listed.tools, prov_slot) {
            match by_name.get(&item.tool.name).copied() {
                None => {
                    let idx = merged.len();
                    by_name.insert(item.tool.name.clone(), idx);
                    merged.push(item);
                }
                Some(idx) if merge_override => {
                    merged[idx] = item;
                }
                Some(_) => {}
            }
        }
    }
    build_detailed_tools(target, merged, &target_slot.enhance, include_disabled)
}

fn cached_logical_exposed_locked(slots: &HashMap<String, Slot>, target: &str) -> Vec<ExposedTool> {
    cached_logical_detailed_locked(slots, target, false)
        .into_iter()
        .map(|d| d.exposed)
        .collect()
}

fn stale_token(err: &anyhow::Error) -> bool {
    let Some(refusal) = err.downcast_ref::<HttpRefusal>() else {
        return false;
    };
    if refusal.status != 401 {
        return false;
    }
    match refusal.challenge.as_deref() {
        Some(challenge) => challenge.contains("invalid_token"),
        None => true,
    }
}

fn rejected(outcome: &Result<Value>) -> bool {
    match outcome {
        Ok(result) => result.get("isError").and_then(Value::as_bool) == Some(true),
        Err(e) => e
            .downcast_ref::<RpcError>()
            .is_some_and(|rpc| rpc.code == -32602 || rpc.code == -32601),
    }
}

fn with_schema_note(outcome: Result<Value>, note: Value) -> Value {
    let mut result = match outcome {
        Ok(result) => result,
        Err(e) => protocol::tool_result_text(&e.to_string(), true),
    };
    if let Some(obj) = result.as_object_mut() {
        let meta = obj.entry("_meta").or_insert_with(|| json!({}));
        if let Some(meta) = meta.as_object_mut() {
            meta.insert("loom/schema".into(), note);
        }
    }
    result
}

fn expose_filtered(
    server: &str,
    listed: &ListedTools,
    enhance: &ServerEnhanceConfig,
) -> Vec<ExposedTool> {
    listed
        .tools
        .iter()
        .filter(|t| enhance::is_tool_enabled(enhance, &t.name))
        .map(|t| {
            let policy = enhance::find_tool_policy(enhance, &t.name);
            enhance::apply_tool_overlay(server, t, policy)
        })
        .collect()
}

fn tool_named(tools: &[ExposedTool], router_name: &str) -> Option<(String, String)> {
    let mut tools = tools.to_vec();
    disambiguate(&mut tools);
    tools
        .into_iter()
        .find(|t| t.router_name == router_name)
        .map(|t| (t.server, t.tool))
}

fn disambiguate(tools: &mut [ExposedTool]) {
    let mut router_names: Vec<String> = tools.iter().map(|t| t.router_name.clone()).collect();
    names::uniquify(&mut router_names);
    for (tool, name) in tools.iter_mut().zip(router_names) {
        tool.router_name = name;
    }
}

/// What `initialize` and `server/discover` tell the client: which servers
/// are behind the proxy, and that a tool's schema can change after the list.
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
pub fn test_config(program: &Path) -> Config {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(body: &str, challenge: Option<&str>) -> anyhow::Error {
        let message = match challenge {
            Some(challenge) => format!("HTTP 401: {body} ({challenge})"),
            None => format!("HTTP 401: {body}"),
        };
        anyhow!(HttpRefusal {
            status: 401,
            message,
            challenge: challenge.map(str::to_string),
        })
    }

    #[test]
    fn a_body_with_parentheses_is_still_an_expired_token() {
        let err = refusal("the token expired (see docs)", None);
        assert!(stale_token(&err), "{}", err);
        let named = refusal("no", Some("Bearer realm=\"mcp\""));
        assert!(
            !stale_token(&named),
            "a challenge that names a header: {named}"
        );
        let expired = refusal("no", Some("Bearer error=\"invalid_token\""));
        assert!(stale_token(&expired), "{expired}");
    }
}
