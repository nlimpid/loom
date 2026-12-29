//! Daemon configuration.
//!
//! One file, `loom.json`, next to the state directory (default
//! `~/.config/loom`). Servers are stdio commands or HTTP/SSE URLs. The
//! file is the source of truth. The running daemon watches it and reloads
//! when the CLI or window writes it.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

pub const DEFAULT_PORT: u16 = 3427;
pub const CONFIG_FILE: &str = "loom.json";
pub const STATE_DIR_ENV: &str = "LOOM_HOME";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Config {
    /// Where the daemon listens. `127.0.0.1` unless `serve --lan`.
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Idle time before a stdio backend is stopped. The next call starts it again.
    #[serde(default = "default_idle_secs", rename = "idleSecs")]
    pub idle_secs: u64,
    /// How long a backend may take to answer one request.
    #[serde(default = "default_call_secs", rename = "callSecs")]
    pub call_secs: u64,
    /// How long a cached `tools/list` is trusted without asking again. A
    /// call to an older list is answered from it and starts a re-list in
    /// the background.
    #[serde(default = "default_revalidate_secs", rename = "revalidateSecs")]
    pub revalidate_secs: u64,
    /// How long a server whose list failed is left out of `tools/list`
    /// before it is dialed again. A call still tries it.
    #[serde(default = "default_retry_secs", rename = "retrySecs")]
    pub retry_secs: u64,
    /// Directory where the daemon writes thin executable CLI shims.
    /// Defaults to `<state_dir>/shims` when unset.
    #[serde(default, rename = "shimsDir", skip_serializing_if = "Option::is_none")]
    pub shims_dir: Option<PathBuf>,
    /// Whether the daemon keeps thin shims synced automatically on config
    /// reloads and schema updates.
    #[serde(default = "default_auto_shims", rename = "autoShims")]
    pub auto_shims: bool,
    /// Which thin executable shims the daemon generates (`server`, `all`, or
    /// `off`). When unset, falls back to `Off` if `autoShims` is `false`,
    /// otherwise `Server`.
    #[serde(default, rename = "shimMode", skip_serializing_if = "Option::is_none")]
    pub shim_mode: Option<ShimMode>,
    #[serde(default)]
    pub servers: Vec<ServerConfig>,
    /// Per-server enhancement policies and runtime overrides, keyed by
    /// server name. Kept alongside `servers` so updating a server's command
    /// or URL never drops its enhancement policies.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub enhancements: BTreeMap<String, ServerEnhanceConfig>,
}

fn default_host() -> String {
    "127.0.0.1".into()
}
fn default_port() -> u16 {
    DEFAULT_PORT
}
fn default_idle_secs() -> u64 {
    600
}
fn default_call_secs() -> u64 {
    50
}
fn default_revalidate_secs() -> u64 {
    30
}
fn default_retry_secs() -> u64 {
    15
}
fn default_auto_shims() -> bool {
    true
}
fn is_false(v: &bool) -> bool {
    !*v
}
fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}
fn is_default_catalog_mode(v: &CatalogMode) -> bool {
    *v == CatalogMode::Full
}

/// Which thin executable CLI shims the daemon manages in `shimsDir`.
/// `Server` writes only one `<server>` shim per enabled logical server;
/// `All` also writes flat `<server>-<kebab-tool>` shims; `Off` disables
/// automatic shims and prunes managed shims on sync.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ShimMode {
    #[default]
    Server,
    All,
    Off,
}

impl ShimMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::All => "all",
            Self::Off => "off",
        }
    }
}

impl std::fmt::Display for ShimMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How a logical server exposes its tools over `/mcp` (`tools/list`).
/// `Full` lists every curated tool directly; `Progressive` collapses the server
/// into three compact meta-tools (`<server>__find_tools`,
/// `<server>__read_tool`, and `<server>__run_tool`) so heavyweight servers do
/// not bloat MCP context while read-only calls stay auto-approvable.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum CatalogMode {
    #[default]
    Full,
    Progressive,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            idle_secs: default_idle_secs(),
            call_secs: default_call_secs(),
            revalidate_secs: default_revalidate_secs(),
            retry_secs: default_retry_secs(),
            shims_dir: None,
            auto_shims: default_auto_shims(),
            shim_mode: None,
            servers: Vec::new(),
            enhancements: BTreeMap::new(),
        }
    }
}

impl Config {
    pub fn listen_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    pub fn server(&self, name: &str) -> Option<&ServerConfig> {
        self.servers.iter().find(|s| s.name == name)
    }

    pub fn enabled(&self) -> impl Iterator<Item = &ServerConfig> {
        self.servers.iter().filter(|s| s.enabled)
    }

    pub fn enhance_for(&self, name: &str) -> ServerEnhanceConfig {
        self.enhancements.get(name).cloned().unwrap_or_default()
    }

    pub fn enhance_for_mut(&mut self, name: &str) -> &mut ServerEnhanceConfig {
        self.enhancements.entry(name.to_string()).or_default()
    }

    pub fn call_secs_for(&self, name: &str) -> u64 {
        self.enhancements
            .get(name)
            .and_then(|e| e.call_secs)
            .unwrap_or(self.call_secs)
            .max(1)
    }

    pub fn poll_secs_for(&self, name: &str) -> Option<u64> {
        self.enhancements
            .get(name)
            .and_then(|e| e.poll_secs)
            .filter(|secs| *secs > 0)
    }

    pub fn resolved_shims_dir(&self, state_dir: &Path) -> PathBuf {
        self.shims_dir
            .clone()
            .unwrap_or_else(|| state_dir.join("shims"))
    }

    pub fn effective_shim_mode(&self) -> ShimMode {
        if let Some(mode) = self.shim_mode {
            mode
        } else if !self.auto_shims {
            ShimMode::Off
        } else {
            ShimMode::Server
        }
    }

    pub fn remove_enhancements(&mut self, name: &str) {
        self.enhancements.remove(name);
    }

    /// Reject self-merges, chained merges (`A -> B -> C`), and cycles
    /// (`A -> B -> A`).
    pub fn validate_merges(&self) -> Result<()> {
        for s in &self.servers {
            let Some(target) = s.merge_target() else {
                continue;
            };
            if target == s.name {
                anyhow::bail!("server {} cannot mergeInto itself", s.name);
            }
            if let Some(target_cfg) = self.server(target) {
                if let Some(next) = target_cfg.merge_target() {
                    anyhow::bail!(
                        "server {} cannot mergeInto {}: {} already merges into {} (chained or cyclic mergeInto is not allowed)",
                        s.name,
                        target,
                        target,
                        next
                    );
                }
            }
        }
        Ok(())
    }
}

/// One icon entry on a tool (MCP `2025-11-25` `icons` metadata).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ToolIcon {
    pub src: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sizes: Vec<String>,
}

/// Non-schema MCP `ToolAnnotations` overrides applied by the proxy.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotationsOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

impl ToolAnnotationsOverride {
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.read_only_hint.is_none()
            && self.destructive_hint.is_none()
            && self.idempotent_hint.is_none()
            && self.open_world_hint.is_none()
    }
}

/// Per-tool enhancement policy. Never modifies the backend's `inputSchema`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ToolPolicy {
    /// Set `false` to hide the tool from `tools/list` and refuse calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Optional exposed alias (`<server>__<alias>`). Calls still hit the
    /// backend's original tool name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// Display title overlay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Description overlay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// MCP `ToolAnnotations` overlay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotationsOverride>,
    /// MCP `2025-11-25` tool icon metadata overlay.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub icons: Vec<ToolIcon>,
    /// Require explicit confirmation (`--yes` / UI confirm) before running.
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_confirm: bool,
    /// Per-tool read-only cache TTL override (seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl_secs: Option<u64>,
    /// Fill missing argument keys before execution without modifying upstream
    /// `inputSchema`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub default_args: BTreeMap<String, Value>,
    /// Always inject or override argument keys before execution without
    /// modifying upstream `inputSchema`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fixed_args: BTreeMap<String, Value>,
}

impl ToolPolicy {
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.alias.is_none()
            && self.title.is_none()
            && self.description.is_none()
            && self
                .annotations
                .as_ref()
                .is_none_or(ToolAnnotationsOverride::is_empty)
            && self.icons.is_empty()
            && !self.require_confirm
            && self.cache_ttl_secs.is_none()
            && self.default_args.is_empty()
            && self.fixed_args.is_empty()
    }
}

/// Per-server enhancement pipeline configuration and runtime overrides.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ServerEnhanceConfig {
    /// Per-server timeout override (seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_secs: Option<u64>,
    /// Optional background schema poll interval (seconds, minimum 1s for
    /// tests; `None` keeps lazy call-driven revalidation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_secs: Option<u64>,
    /// Parse pure-JSON text responses into `structuredContent` and mirror
    /// `structuredContent` into a text item when missing.
    #[serde(default, skip_serializing_if = "is_false")]
    pub normalize_structured_output: bool,
    /// Default cache TTL (seconds) for tools marked `readOnlyHint: true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl_secs: Option<u64>,
    /// Max automatic retries for `readOnlyHint` or `idempotentHint` tools on
    /// transient transport/5xx failures.
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub max_retries: u8,
    /// Max concurrent in-flight tool calls to this server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<usize>,
    /// Max tool calls per minute to this server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_rpm: Option<u32>,
    /// Refuse calls to tools with `destructiveHint: true` unless confirmed.
    #[serde(default, skip_serializing_if = "is_false")]
    pub guard_destructive: bool,
    /// How this server exposes its curated tools over `/mcp` (`full` or
    /// `progressive`).
    #[serde(default, skip_serializing_if = "is_default_catalog_mode")]
    pub catalog_mode: CatalogMode,
    /// Case-insensitive `*` glob patterns; when non-empty, only matching tools
    /// are exposed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include_tools: Vec<String>,
    /// Case-insensitive `*` glob patterns; matching tools are hidden and
    /// blocked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_tools: Vec<String>,
    /// Per-tool overrides keyed by backend tool name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tools: BTreeMap<String, ToolPolicy>,
}

impl ServerEnhanceConfig {
    pub fn is_empty(&self) -> bool {
        self.call_secs.is_none()
            && self.poll_secs.is_none()
            && !self.normalize_structured_output
            && self.cache_ttl_secs.is_none()
            && self.max_retries == 0
            && self.max_concurrency.is_none()
            && self.rate_limit_rpm.is_none()
            && !self.guard_destructive
            && self.catalog_mode == CatalogMode::Full
            && self.include_tools.is_empty()
            && self.exclude_tools.is_empty()
            && self.tools.is_empty()
    }
}

/// One backend. `command` is a stdio server or external `cli` provider; `url`
/// is Streamable HTTP (`http` / `https`) or the older SSE transport (`sse`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServerConfig {
    pub name: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// `stdio` (default when `command` is set), `http`, `sse`, or `cli`.
    #[serde(default)]
    pub transport: Transport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Arguments appended to `<command> <args...>` when discovering a `cli`
    /// provider manifest. Defaults to `["--loom-manifest"]` when empty.
    #[serde(
        default,
        rename = "manifestArgs",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub manifest_args: Vec<String>,
    /// Arguments appended to `<command> <args...>` before `<tool_name>` when
    /// invoking a `cli` provider tool. Defaults to `["--loom-call"]` when
    /// empty.
    #[serde(default, rename = "callArgs", skip_serializing_if = "Vec::is_empty")]
    pub call_args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// What this server is for, shown in `initialize` instructions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    /// Optional target logical server name to merge this backend's tools,
    /// resources, and prompts into.
    #[serde(default, rename = "mergeInto", skip_serializing_if = "Option::is_none")]
    pub merge_into: Option<String>,
    /// When `true` and `mergeInto` is set, this provider overrides same-named
    /// tools on the target server; when `false`, it fills missing tools only.
    #[serde(default, rename = "mergeOverride", skip_serializing_if = "is_false")]
    pub merge_override: bool,
}

fn default_enabled() -> bool {
    true
}

impl ServerConfig {
    /// An empty server, for tests that fill in the fields they care about.
    pub fn blank() -> Self {
        Self {
            name: String::new(),
            enabled: true,
            transport: Transport::Stdio,
            command: None,
            args: Vec::new(),
            manifest_args: Vec::new(),
            call_args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            about: None,
            merge_into: None,
            merge_override: false,
        }
    }

    pub fn resolved_manifest_args(&self) -> Vec<String> {
        if self.manifest_args.is_empty() {
            vec!["--loom-manifest".to_string()]
        } else {
            self.manifest_args.clone()
        }
    }

    pub fn resolved_call_args(&self) -> Vec<String> {
        if self.call_args.is_empty() {
            vec!["--loom-call".to_string()]
        } else {
            self.call_args.clone()
        }
    }

    pub fn merge_target(&self) -> Option<&str> {
        self.merge_into
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    #[default]
    Stdio,
    Http,
    Sse,
    Cli,
}

impl ServerConfig {
    pub fn resolved_transport(&self) -> Transport {
        if self.transport != Transport::Stdio {
            return self.transport;
        }
        match self.url.as_deref() {
            Some(u) if u.starts_with("http://") || u.starts_with("https://") => Transport::Http,
            Some(_) => Transport::Sse,
            None => Transport::Stdio,
        }
    }

    pub fn validate(&self) -> Result<()> {
        validate_server_name(&self.name)?;
        if let Some(target) = self.merge_target() {
            validate_server_name(target)?;
            if target == self.name {
                anyhow::bail!("server {} cannot mergeInto itself", self.name);
            }
        }
        match self.resolved_transport() {
            Transport::Stdio | Transport::Cli
                if self.command.as_deref().unwrap_or("").is_empty() =>
            {
                anyhow::bail!("server {} needs a command", self.name)
            }
            Transport::Http | Transport::Sse if self.url.as_deref().unwrap_or("").is_empty() => {
                anyhow::bail!("server {} needs a url", self.name)
            }
            _ => Ok(()),
        }
    }
}

fn validate_server_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 48 {
        anyhow::bail!("server name must be 1 to 48 characters");
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        anyhow::bail!("server name {name:?} may only use letters, digits, '-' and '_'");
    }
    Ok(())
}

pub fn state_dir() -> PathBuf {
    if let Some(home) = std::env::var_os(STATE_DIR_ENV) {
        return PathBuf::from(home);
    }
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(config).join("loom");
    }
    let home = std::env::var_os("HOME").unwrap_or_else(|| "/tmp".into());
    PathBuf::from(home).join(".config").join("loom")
}

pub fn config_path() -> PathBuf {
    state_dir().join(CONFIG_FILE)
}

pub fn token_path() -> PathBuf {
    state_dir().join("token")
}

/// Where a running daemon bound, `host:port`. `loom serve --addr` and
/// `--lan` listen somewhere other than what `loom.json` says, and the CLI
/// and the window both need the address that is actually open.
pub fn listen_path() -> PathBuf {
    state_dir().join("listen")
}

/// The address a running daemon bound, when it has written one. Absent
/// when no daemon has started in this state directory, in which case the
/// caller uses the address in `loom.json`.
pub fn bound_addr() -> Option<String> {
    let text = std::fs::read_to_string(listen_path()).ok()?;
    let addr = text.trim();
    (!addr.is_empty()).then(|| addr.to_string())
}

/// Record the address [`crate::server::Front::serve`] bound. The host is
/// rewritten when it is unspecified: a browser and the CLI cannot connect
/// to `0.0.0.0`.
pub fn write_bound_addr(addr: std::net::SocketAddr) -> Result<()> {
    let host = match addr.ip() {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_string(),
        std::net::IpAddr::V6(ip) if ip.is_unspecified() => "::1".to_string(),
        other => other.to_string(),
    };
    std::fs::create_dir_all(state_dir())
        .with_context(|| format!("creating {}", state_dir().display()))?;
    std::fs::write(listen_path(), format!("{host}:{}\n", addr.port()))
        .with_context(|| format!("writing {}", listen_path().display()))
}

/// The daemon's bearer token: 32 random bytes as hex, in `state_dir()/token`,
/// mode 0600. Created when missing and kept after that, so an entry printed
/// by `loom mcp --lan` keeps working across restarts.
pub fn load_or_create_token() -> Result<String> {
    let path = token_path();
    if let Ok(text) = std::fs::read_to_string(&path) {
        let token = text.trim();
        if !token.is_empty() {
            return Ok(token.to_string());
        }
    }
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|e| anyhow::anyhow!("no randomness for the token: {e}"))?;
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    std::fs::create_dir_all(state_dir())
        .with_context(|| format!("creating {}", state_dir().display()))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(&path)
        .with_context(|| format!("writing {}", path.display()))?;
    std::io::Write::write_all(&mut file, format!("{token}\n").as_bytes())?;
    Ok(token)
}

pub fn load(path: &Path) -> Result<Config> {
    if !path.exists() {
        return Ok(Config::default());
    }
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let raw: Value =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let mut cfg: Config = serde_json::from_value(raw.clone())
        .with_context(|| format!("parsing {}", path.display()))?;
    // Also honor inline per-server `enhance`, `callSecs`, and `pollSecs`
    // written inside `servers[]` so hand-edited configs and external CLI
    // tools work seamlessly alongside top-level `enhancements`.
    if let Some(servers) = raw.get("servers").and_then(Value::as_array) {
        for entry in servers {
            let Some(name) = entry.get("name").and_then(Value::as_str) else {
                continue;
            };
            let mut merged = cfg.enhance_for(name);
            let mut changed = false;
            if let Some(inline) = entry.get("enhance") {
                if let Ok(parsed) = serde_json::from_value::<ServerEnhanceConfig>(inline.clone()) {
                    merge_enhance(&mut merged, parsed);
                    changed = true;
                }
            }
            if let Some(call_secs) = entry.get("callSecs").and_then(Value::as_u64) {
                merged.call_secs = Some(call_secs);
                changed = true;
            }
            if let Some(poll_secs) = entry.get("pollSecs").and_then(Value::as_u64) {
                merged.poll_secs = Some(poll_secs);
                changed = true;
            }
            if changed && !merged.is_empty() {
                cfg.enhancements.insert(name.to_string(), merged);
            }
        }
    }
    for s in &cfg.servers {
        s.validate()?;
    }
    cfg.validate_merges()?;
    Ok(cfg)
}

fn merge_enhance(dst: &mut ServerEnhanceConfig, src: ServerEnhanceConfig) {
    if src.call_secs.is_some() {
        dst.call_secs = src.call_secs;
    }
    if src.poll_secs.is_some() {
        dst.poll_secs = src.poll_secs;
    }
    if src.normalize_structured_output {
        dst.normalize_structured_output = true;
    }
    if src.cache_ttl_secs.is_some() {
        dst.cache_ttl_secs = src.cache_ttl_secs;
    }
    if src.max_retries > 0 {
        dst.max_retries = src.max_retries;
    }
    if src.max_concurrency.is_some() {
        dst.max_concurrency = src.max_concurrency;
    }
    if src.rate_limit_rpm.is_some() {
        dst.rate_limit_rpm = src.rate_limit_rpm;
    }
    if src.guard_destructive {
        dst.guard_destructive = true;
    }
    if src.catalog_mode != CatalogMode::Full {
        dst.catalog_mode = src.catalog_mode;
    }
    if !src.include_tools.is_empty() {
        dst.include_tools = src.include_tools;
    }
    if !src.exclude_tools.is_empty() {
        dst.exclude_tools = src.exclude_tools;
    }
    for (tool, policy) in src.tools {
        dst.tools.insert(tool, policy);
    }
}

pub fn save(path: &Path, cfg: &Config) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(cfg)?;
    let tmp = path.with_extension("json.tmp");
    // The file holds bearer tokens. 0600, the same as the daemon token,
    // so another user on the machine cannot read them.
    write_private(&tmp, text + "\n")?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

fn write_private(path: &Path, text: String) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("writing {}", path.display()))?;
    file.write_all(text.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_follows_url_when_unset() {
        let s = ServerConfig {
            name: "docs".into(),
            url: Some("https://example.test/mcp".into()),
            ..ServerConfig::blank()
        };
        assert_eq!(s.resolved_transport(), Transport::Http);
        s.validate().unwrap();
    }

    #[test]
    fn rejects_a_bad_name() {
        let s = ServerConfig {
            name: "has space".into(),
            command: Some("echo".into()),
            ..ServerConfig::blank()
        };
        assert!(s.validate().is_err());
    }

    #[test]
    fn cli_transport_and_merge_validation_reject_self_and_chains() {
        let mut cli = ServerConfig::blank();
        cli.name = "opscli".into();
        cli.transport = Transport::Cli;
        cli.command = Some("opscli".into());
        cli.merge_into = Some("dbhub".into());
        cli.validate().unwrap();
        assert_eq!(cli.resolved_manifest_args(), vec!["--loom-manifest"]);
        assert_eq!(cli.resolved_call_args(), vec!["--loom-call"]);

        let mut self_merge = cli.clone();
        self_merge.merge_into = Some("opscli".into());
        assert!(self_merge.validate().is_err());

        let mut target = ServerConfig::blank();
        target.name = "dbhub".into();
        target.url = Some("https://dbhub.test/mcp".into());
        target.merge_into = Some("other".into());
        let cfg = Config {
            servers: vec![cli, target],
            ..Config::default()
        };
        assert!(cfg.validate_merges().is_err());
    }

    #[test]
    fn inline_server_enhancements_load_into_config() {
        let dir = std::env::temp_dir().join(format!("loom-cfg-enhance-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("loom.json");
        std::fs::write(
            &path,
            r#"{
                "servers": [{
                    "name": "docs",
                    "command": "python3",
                    "callSecs": 12,
                    "pollSecs": 15,
                    "enhance": {
                        "normalizeStructuredOutput": true,
                        "guardDestructive": true,
                        "cacheTtlSecs": 30,
                        "tools": {
                            "delete": { "requireConfirm": true }
                        }
                    }
                }]
            }"#,
        )
        .unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.call_secs_for("docs"), 12);
        assert_eq!(loaded.poll_secs_for("docs"), Some(15));
        let e = loaded.enhance_for("docs");
        assert!(e.normalize_structured_output);
        assert!(e.guard_destructive);
        assert_eq!(e.cache_ttl_secs, Some(30));
        assert!(e.tools["delete"].require_confirm);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shim_mode_defaults_and_fallback_respect_auto_shims() {
        let def = Config::default();
        assert_eq!(def.effective_shim_mode(), ShimMode::Server);

        let legacy_off = Config {
            auto_shims: false,
            shim_mode: None,
            ..Config::default()
        };
        assert_eq!(legacy_off.effective_shim_mode(), ShimMode::Off);

        let explicit_all = Config {
            auto_shims: false,
            shim_mode: Some(ShimMode::All),
            ..Config::default()
        };
        assert_eq!(explicit_all.effective_shim_mode(), ShimMode::All);

        let explicit_off = Config {
            auto_shims: true,
            shim_mode: Some(ShimMode::Off),
            ..Config::default()
        };
        assert_eq!(explicit_off.effective_shim_mode(), ShimMode::Off);

        let parsed: Config = serde_json::from_str(r#"{"shimMode": "all"}"#).unwrap();
        assert_eq!(parsed.shim_mode, Some(ShimMode::All));
        assert_eq!(parsed.effective_shim_mode(), ShimMode::All);
    }
}
