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
//! [`Pool::store_listed`], which compares fingerprints and broadcasts a
//! change, so each connected client is told.
//!
//! This is the part of magpie's hub worth keeping: `backend.tools` caches
//! until the server says otherwise, and `streamConn.read` treats
//! `notifications/tools/list_changed` as "list again"
//! (`internal/library/mcp_hub.go`).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Weak;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use anyhow::anyhow;
use anyhow::Context;
use anyhow::Result;
use serde_json::json;
use serde_json::Value;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::sync::Mutex;
use tokio::sync::RwLock;
use tokio::task::JoinSet;

use crate::auth;
use crate::backend::next_generation;
use crate::backend::Connection;
use crate::backend::HttpRefusal;
use crate::backend::ListedTools;
use crate::backend::SchemaEvent;
use crate::config::Config;
use crate::config::ServerConfig;
use crate::config::{self};
use crate::names::SEP;
use crate::names::{self};
use crate::protocol::RpcError;
use crate::protocol::Tool;
use crate::protocol::{self};
use crate::saved;
use crate::schema_diff;
use crate::store::RefreshGrant;
use crate::store::Store;
use crate::store::{self};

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
    pub spec: Tool,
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
    /// background re-list and the concurrent list in `list_report`.
    me: Weak<Pool>,
    slots: RwLock<HashMap<String, Slot>>,
    idle: RwLock<Duration>,
    call_timeout: RwLock<Duration>,
    revalidate: RwLock<Duration>,
    retry: RwLock<Duration>,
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
    /// `loom.json`, which a refresh rewrites with the new bearer.
    config_path: std::path::PathBuf,
    /// `schemas/` next to the login database: each server's last list, so
    /// a restarted daemon answers `tools/list` without starting anything.
    schemas_dir: std::path::PathBuf,
}

impl Pool {
    /// `loom.json` for this pool. The daemon's is the user's; a test's is
    /// the directory it passed to [`Pool::start`].
    pub fn config_path(&self) -> &std::path::Path {
        &self.config_path
    }

    /// `state_dir` holds `loom.json`, `loom.db` and `schemas/`. The daemon
    /// passes `config::state_dir()`; a test passes its own directory, so it
    /// never writes into the user's and never shares one with another test.
    pub async fn start(cfg: &Config, state_dir: &std::path::Path) -> Arc<Self> {
        let (schema_tx, _) = broadcast::channel(SCHEMA_BUS);
        let (events, mut event_rx) = mpsc::channel::<SchemaEvent>(64);
        let pool = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            slots: RwLock::new(HashMap::new()),
            idle: RwLock::new(Duration::from_secs(cfg.idle_secs.max(1))),
            call_timeout: RwLock::new(Duration::from_secs(cfg.call_secs.max(1))),
            revalidate: RwLock::new(Duration::from_secs(cfg.revalidate_secs)),
            retry: RwLock::new(Duration::from_secs(cfg.retry_secs)),
            schema_tx,
            events,
            refresh_locks: Mutex::new(HashMap::new()),
            store_path: state_dir.join("loom.db"),
            config_path: state_dir.join(config::CONFIG_FILE),
            schemas_dir: state_dir.join("schemas"),
        });
        // Removals and renames while no daemon ran; `apply_config` handles
        // the ones made while this one runs.
        saved::sweep(&pool.schemas_dir, cfg);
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
    /// A removed server's saved list is deleted, and so is the list of a
    /// name that now points at another backend. A disabled server keeps it.
    pub async fn apply_config(&self, cfg: &Config) {
        *self.idle.write().await = Duration::from_secs(cfg.idle_secs.max(1));
        *self.call_timeout.write().await = Duration::from_secs(cfg.call_secs.max(1));
        *self.revalidate.write().await = Duration::from_secs(cfg.revalidate_secs);
        *self.retry.write().await = Duration::from_secs(cfg.retry_secs);

        let mut old = self.slots.write().await;
        let mut next = HashMap::new();
        let mut stopped: Vec<Arc<Connection>> = Vec::new();
        let mut forget: Vec<String> = Vec::new();
        for server in cfg.enabled() {
            if let Some(mut slot) = old.remove(&server.name) {
                if same_backend(&slot.cfg, server) {
                    // A new bearer or env has to go out on a new connection.
                    // The list is the same server's list, so it stays.
                    if slot.cfg.headers != server.headers || slot.cfg.env != server.env {
                        if let Some(conn) = slot.conn.take() {
                            stopped.push(conn);
                        }
                    }
                    slot.cfg = server.clone();
                    next.insert(server.name.clone(), slot);
                    continue;
                }
                if let Some(conn) = slot.conn.take() {
                    stopped.push(conn);
                }
                saved::remove(&self.schemas_dir, &server.name);
            }
            let mut slot = fresh_slot(server.clone());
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
                // Re-list so the notice carries the new schemas. A failure
                // still notifies: clients list again, and a server that
                // can't be reached is simply absent from that list.
                let Some(pool) = self.me.upgrade() else {
                    return;
                };
                tokio::spawn(async move {
                    match pool.relist_held(&server, Some(now)).await {
                        // The server said its tools changed, so clients hear
                        // it even when the list came back the same.
                        // `store_listed` already told them when the
                        // fingerprint moved.
                        Ok(listed) => {
                            if before
                                .as_ref()
                                .is_none_or(|fp| *fp == listed.tools.fingerprint)
                            {
                                pool.broadcast_server(&server, &listed.tools);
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

    fn broadcast_server(&self, server: &str, listed: &ListedTools) {
        let _ = self.schema_tx.send(SchemaNotice {
            server: server.to_string(),
            fingerprint: listed.fingerprint.clone(),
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
            if let Some(conn) = slot.conn.as_ref().filter(|c| !c.is_closed()) {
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
            cfg.headers
                .insert("Authorization".into(), format!("Bearer {bearer}"));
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
            cfg.headers
                .insert("Authorization".into(), format!("Bearer {bearer}"));
            let conn =
                Arc::new(Connection::dial(&cfg, self.events.clone(), next_generation()).await?);
            conn.initialize(timeout).await?;
            return self.store_conn(name, conn).await;
        }
        // Stored only after initialize. A connection whose first request
        // failed has a worker that already exited, and storing it would
        // make the next call reuse that instead of dialing again.
        self.store_conn(name, conn).await
    }

    /// Keep `listed`. Its generation no longer matches, so it is not
    /// trusted: a list still answers from it, and a call re-lists on the
    /// new connection, which is where a restart's schema change is seen.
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

    /// The bearer to dial with, when the stored one is inside its last
    /// minute. `None` means dial with the header the config already has:
    /// the token is not due, or this server has nothing to refresh with.
    async fn fresh_bearer(&self, name: &str) -> Result<Option<String>> {
        let grant = match Store::open(&self.store_path).and_then(|s| s.refresh_grant(name)) {
            Ok(Some(grant)) if auth::due(grant.expires_at, store::unix_now()) => grant,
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
        // The wait may have been for a refresh that already finished.
        // Posting the token we arrived with would spend one the other
        // caller already rotated.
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

    /// Drop the connection a rejected token was sent on, so the retry dials
    /// again instead of reusing a worker that already exited.
    async fn drop_conn(&self, name: &str) {
        let conn = {
            let mut slots = self.slots.write().await;
            slots.get_mut(name).and_then(|slot| slot.conn.take())
        };
        if let Some(conn) = conn {
            conn.shutdown().await;
        }
    }

    /// The server's tools, from the cache when `need` allows it.
    async fn tools_of(&self, name: &str, need: Need) -> Result<ListedTools> {
        Ok(self.lookup(name, need).await?.tools)
    }

    async fn lookup(&self, name: &str, need: Need) -> Result<Listed> {
        enum Next {
            Cached(Listed),
            /// Answer from the cache and re-list behind it.
            Revalidate(Listed),
            /// Re-list unless a list newer than this lands first.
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

    /// [`Self::relist`] counted as work in flight, so the idle sweep does
    /// not stop the connection mid-list.
    async fn relist_held(&self, name: &str, after: Option<Instant>) -> Result<Listed> {
        self.with_server(
            name,
            true,
            |_, _| async move { self.relist(name, after).await },
        )
        .await
    }

    /// Ask the backend for its tools, one re-list at a time per server. A
    /// caller that waited behind another re-list takes that one's answer
    /// when it was asked after `after`, the list this caller found wanting.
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
        let timeout = *self.call_timeout.read().await;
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
                Err(e)
            }
        }
    }

    /// The one place a list is stored. A fingerprint that moved keeps the
    /// old list as `previous` and tells every client; the same fingerprint
    /// only marks the cache fresh.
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
        let changed = {
            let mut slots = self.slots.write().await;
            let Some(slot) = slots.get_mut(name) else {
                return listed;
            };
            let old = slot.listed.take();
            let first = old.is_none();
            // A list_changed that arrived after this list was asked for
            // still stands.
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
            // A list the file already holds is not written again.
            let save = (changed || first).then(|| saved::Saved {
                tools: listed.tools.clone(),
                previous: slot.previous.clone(),
                changed_at: slot.changed_at,
            });
            (changed, save.map(|save| (slot.cfg.clone(), save)))
        };
        let (changed, save) = changed;
        if let Some((cfg, save)) = save {
            if let Err(e) = saved::save(&self.schemas_dir, &cfg, &save) {
                tracing::warn!(server = %name, "could not save the tool list: {e}");
            }
        }
        if changed {
            tracing::info!(server = %name, "tools/list changed");
            self.broadcast_server(name, &listed.tools);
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

    /// One tool of one server, for a caller that names both.
    pub async fn tool(&self, server: &str, tool: &str, need: Need) -> Result<Option<ExposedTool>> {
        let listed = self.tools_of(server, need).await?;
        Ok(expose(server, &listed).into_iter().find(|t| t.tool == tool))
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
        // Concurrently, so one slow server does not hold the others.
        let pool = self.me.upgrade().expect("the pool lives in an Arc");
        let mut set = JoinSet::new();
        for name in self.server_names().await {
            let pool = pool.clone();
            set.spawn(async move {
                let listed = pool.tools_of(&name, Need::List).await;
                (name, listed)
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
        for (name, listed) in results {
            match listed {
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
        let (server, tool) = self
            .resolve(router_name)
            .await
            .ok_or_else(|| anyhow!("unknown tool {router_name}: no enabled server lists it"))?;
        self.with_server_once(&server, |_, timeout| {
            let (server, tool, arguments) = (server.clone(), tool.clone(), arguments.clone());
            async move { self.call_checked(&server, &tool, arguments, timeout).await }
        })
        .await
    }

    /// A call against the schema the backend has now. An untrusted list is
    /// re-listed first. When the backend rejects the call and the list it
    /// was made against was not re-listed for it, re-list once; if the
    /// tool's key moved, the change rides along in `_meta["loom/schema"]`.
    /// The call is never sent again.
    async fn call_checked(
        &self,
        server: &str,
        tool: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let started = Instant::now();
        // A list that fails does not stop the call: the backend is the
        // judge of its own arguments, and the call may still go through.
        let used = match self.lookup(server, Need::Call).await {
            Ok(used) => Some(used),
            Err(e) => {
                tracing::warn!(%server, "tools/list before the call failed: {e}");
                None
            }
        };
        let conn = self.connect(server).await?;
        let outcome = conn.call_tool(tool, arguments, timeout).await;
        let Some(used) = used else { return outcome };
        if !rejected(&outcome) || used.at >= started || used.at.elapsed() < EXPLAIN_MIN_AGE {
            return outcome;
        }
        let Ok(fresh) = self.relist(server, Some(used.at)).await else {
            return outcome;
        };
        let before = used.tools.tools.iter().find(|t| t.name == tool);
        let after = fresh.tools.tools.iter().find(|t| t.name == tool);
        if before.map(Tool::key) == after.map(Tool::key) {
            return outcome;
        }
        let changed_at = {
            let slots = self.slots.read().await;
            slots.get(server).and_then(|s| s.changed_at)
        };
        // A tool missing on one side diffs as one with no properties;
        // `listed` says whether it is still there.
        let none = Tool {
            name: tool.to_string(),
            title: None,
            description: None,
            input_schema: None,
            output_schema: None,
            annotations: None,
            meta: None,
        };
        let mut note = json!(schema_diff::diff(
            before.unwrap_or(&none),
            after.unwrap_or(&none)
        ));
        note["server"] = json!(server);
        note["tool"] = json!(tool);
        note["listed"] = json!(after.is_some());
        note["changedAt"] = json!(changed_at
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_secs()));
        Ok(with_schema_note(outcome, note))
    }

    /// One server's tools, for `POST /api/call`, which needs every tool of
    /// the server to match a typed name and to say what is served. Lists
    /// only `server`. `relist` asks the backend again even when the cache
    /// is trusted: a refusal is made against a list fetched for it.
    pub async fn server_tools(&self, server: &str, relist: bool) -> Result<Vec<ExposedTool>> {
        let listed = if relist {
            self.relist_held(server, Some(Instant::now())).await?.tools
        } else {
            self.tools_of(server, Need::Call).await?
        };
        Ok(expose(server, &listed))
    }

    /// Call `tool` on `server`, by its backend name. No router-name lookup,
    /// so a server named `a__b` is never confused with `a`. An `Err` is a
    /// transport failure; a tool that failed is an `Ok` with `isError`,
    /// carrying `_meta["loom/schema"]` when the schema moved.
    ///
    /// The call itself is never sent again. A 401 whose challenge says the
    /// token expired is refreshed, and the caller gets that refusal: a tool
    /// call can have run on the backend before the 401 came back, and
    /// sending it a second time would run it twice. A list is not a call,
    /// and [`Self::with_server`] does retry one.
    pub async fn call_on(&self, server: &str, tool: &str, arguments: Value) -> Result<Value> {
        self.with_server_once(server, |_, timeout| {
            let arguments = arguments.clone();
            async move { self.call_checked(server, tool, arguments, timeout).await }
        })
        .await
    }

    /// Run `f` while this server counts as busy, and do not run it again.
    /// A stale token is still refreshed, so the next caller dials with the
    /// new bearer; this one returns the refusal. `f` is not called twice;
    /// the bound is `FnMut` because that is what [`Self::with_server`] takes.
    async fn with_server_once<F, Fut, T>(&self, name: &str, f: F) -> Result<T>
    where
        F: FnMut(Arc<Connection>, Duration) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        self.with_server(name, false, f).await
    }

    /// Run `f` while this server counts as busy. When `retry` is set and
    /// the attempt comes back as an expired token, refresh and run `f`
    /// once more on the new connection. A tool call passes `false`: the
    /// call may already have run.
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
        let timeout = *self.call_timeout.read().await;
        let result = async {
            let conn = self.connect(name).await?;
            match f(conn, timeout).await {
                Err(e) if stale_token(&e) => {
                    // Refresh either way. A list is asked again on the new
                    // bearer; a call is not, because it may already have run.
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
        let names = self.server_names().await;
        {
            let slots = self.slots.read().await;
            let mut exposed = Vec::new();
            let mut uncached = false;
            for name in &names {
                let Some(slot) = slots.get(name) else {
                    continue;
                };
                let Some(listed) = &slot.listed else {
                    uncached = true;
                    continue;
                };
                exposed.extend(expose(name, &listed.tools));
            }
            // The suffix is added across every server's tools, the same way
            // `list_all` names them. A server with nothing cached yet can
            // hold the tool, so the name is only trusted once every server
            // has listed.
            if !uncached {
                if let Some(found) = tool_named(&exposed, router_name) {
                    return Some(found);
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
            if let Ok(listed) = self.tools_of(&name, Need::List).await {
                if let Some((server, tool)) = tool_named(&expose(&name, &listed), router_name) {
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
        previous: None,
        changed_at: None,
        failed: None,
        relist: Arc::new(Mutex::new(())),
        busy: 0,
        idle_since: None,
    }
}

/// The same server, not the same login. A token refresh rewrites the
/// bearer and the env it rode in on, and `saved::backend_of` already
/// leaves both out of a backend's identity. Comparing them here made
/// `apply_config` treat the refresh as a new server and delete the list.
fn same_backend(a: &ServerConfig, b: &ServerConfig) -> bool {
    a.command == b.command
        && a.args == b.args
        && a.cwd == b.cwd
        && a.url == b.url
        && a.resolved_transport() == b.resolved_transport()
}

/// A 401 that is about the token, not about a missing header. The
/// challenge Linear sends for an expired bearer carries `invalid_token`;
/// a server that only says 401 is treated the same, because that is all
/// some of them say. A 401 whose challenge names a header is not one of
/// these. The challenge is its own field: the message wraps it in
/// parentheses, and a body that contains one is not a challenge.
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

/// The backend refused the call: a JSON-RPC invalid params or unknown
/// method, or a tool result with `isError`.
fn rejected(outcome: &Result<Value>) -> bool {
    match outcome {
        Ok(result) => result.get("isError").and_then(Value::as_bool) == Some(true),
        Err(e) => e
            .downcast_ref::<RpcError>()
            .is_some_and(|rpc| rpc.code == -32602 || rpc.code == -32601),
    }
}

/// The rejection as a tool result with the schema change in `_meta`. An
/// error becomes the tool error the client would have seen anyway.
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

/// The backend tool name behind `router_name`, after the same suffix
/// `disambiguate` adds. Matching the unsuffixed name sends `a-b_2` to a
/// backend whose tool is `a-b`.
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

    /// A body that contains parentheses is not a challenge. Reading the
    /// message treated it as one, and a token that had expired was not refreshed.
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
