//! Daemon configuration.
//!
//! One file, `loom.json`, next to the state directory (default
//! `~/.config/loom`). Servers are stdio commands or HTTP/SSE URLs. The
//! file is the source of truth. The running daemon watches it and reloads
//! when the CLI writes it.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use serde::Deserialize;
use serde::Serialize;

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
    #[serde(default)]
    pub servers: Vec<ServerConfig>,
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

impl Default for Config {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            idle_secs: default_idle_secs(),
            call_secs: default_call_secs(),
            revalidate_secs: default_revalidate_secs(),
            retry_secs: default_retry_secs(),
            servers: Vec::new(),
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
}

/// One backend. `command` is a stdio server; `url` is Streamable HTTP
/// (`http` / `https`) or the older SSE transport (`sse`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServerConfig {
    pub name: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// `stdio` (default when `command` is set), `http`, or `sse`.
    #[serde(default)]
    pub transport: Transport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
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
            env: BTreeMap::new(),
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            about: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    #[default]
    Stdio,
    Http,
    Sse,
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
        if self.name.is_empty() || self.name.len() > 48 {
            anyhow::bail!("server name must be 1 to 48 characters");
        }
        if !self
            .name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            anyhow::bail!(
                "server name {:?} may only use letters, digits, '-' and '_'",
                self.name
            );
        }
        match self.resolved_transport() {
            Transport::Stdio if self.command.as_deref().unwrap_or("").is_empty() => {
                anyhow::bail!("server {} needs a command", self.name)
            }
            Transport::Http | Transport::Sse if self.url.as_deref().unwrap_or("").is_empty() => {
                anyhow::bail!("server {} needs a url", self.name)
            }
            _ => Ok(()),
        }
    }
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
    let cfg: Config =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    for s in &cfg.servers {
        s.validate()?;
    }
    Ok(cfg)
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
            enabled: true,
            transport: Transport::Stdio,
            command: None,
            args: vec![],
            env: BTreeMap::new(),
            cwd: None,
            url: Some("https://example.test/mcp".into()),
            headers: BTreeMap::new(),
            about: None,
        };
        assert_eq!(s.resolved_transport(), Transport::Http);
        s.validate().unwrap();
    }

    #[test]
    fn rejects_a_bad_name() {
        let s = ServerConfig {
            name: "has space".into(),
            enabled: true,
            transport: Transport::Stdio,
            command: Some("echo".into()),
            args: vec![],
            env: BTreeMap::new(),
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            about: None,
        };
        assert!(s.validate().is_err());
    }
}
