//! The browser login.
//!
//! A server added with `loom server add-url` and no header answers `401`
//! and names its authorization server. This module does what a person at a
//! browser does after that: register a client, open the consent page, take
//! the redirect back, and exchange the code. The result is written to the
//! database and to `loom.json`, which is the signal a running daemon reads
//! to start sending the token.
//!
//! The consent page is the authorization server's. Loom only builds the
//! URL and listens for the redirect, so a test stands in for the person by
//! requesting that URL and following nothing.

use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::Deserialize;
use sha2::Digest;
use sha2::Sha256;

use crate::config::Config;
use crate::config::{self};
use crate::protocol;
use crate::store::RefreshGrant;
use crate::store::Store;

const CLIENT_NAME: &str = "loom";

#[derive(Debug, Deserialize)]
struct ProtectedResource {
    authorization_servers: Vec<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ServerMetadata {
    authorization_endpoint: String,
    token_endpoint: String,
    #[serde(default)]
    registration_endpoint: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ClientRegistration {
    client_id: String,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    /// Seconds until the access token expires, as the token endpoint
    /// reported it. Absent means the server did not say.
    #[serde(default)]
    expires_in: Option<i64>,
}

/// The page the button opens, and where the browser comes back to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login {
    pub url: String,
    pub redirect: String,
}

struct Pending {
    name: String,
    verifier: String,
    state: String,
    resource: String,
    redirect: String,
    token_endpoint: String,
    client_id: String,
}

/// The logins that have been handed to a browser and not finished. A second
/// click must not replace the first: the person may still be on the consent
/// page of the first one, and its callback would then arrive with a state
/// the daemon no longer knows.
pub struct LoginFlow {
    http: reqwest::Client,
    pending: tokio::sync::Mutex<Vec<Pending>>,
}

impl LoginFlow {
    pub fn new() -> Result<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
            .context("login client")?;
        Ok(Self {
            http,
            pending: tokio::sync::Mutex::new(Vec::new()),
        })
    }

    /// Register if this server has no client yet, and build the consent
    /// URL. The database moves to `pending` before the browser opens.
    pub async fn begin(
        &self,
        store_path: &std::path::Path,
        name: &str,
        redirect: &str,
    ) -> Result<Login> {
        let cfg = config::load(&config::config_path())?;
        let server = cfg
            .server(name)
            .with_context(|| format!("no server {name}"))?
            .clone();
        let resource = server.url.clone().context("login needs an http server")?;
        let (meta, scopes) = discover(&self.http, &resource).await?;
        // Opened after the await. A connection is not `Send`, and this
        // future runs on the daemon's spawned tasks.
        let store = Store::open(store_path)?;
        // A stored client is only good for the redirect it was registered
        // with. Linear rejects any other one as "invalid redirect URI", so
        // a callback that moved means registering again.
        let client_id = match store.client(name)? {
            Some((id, Some(registered))) if registered == redirect => id,
            _ => {
                let endpoint = meta.registration_endpoint.as_deref().context(
                    "the server has no registration endpoint, so it cannot sign an unknown client in",
                )?;
                register(&self.http, endpoint, redirect).await?
            }
        };
        store.pending(name, &resource, &client_id, redirect)?;

        let verifier = random_b64(32);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let state = random_b64(16);
        let mut url = reqwest::Url::parse(&meta.authorization_endpoint)?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("response_type", "code");
            q.append_pair("client_id", &client_id);
            q.append_pair("redirect_uri", redirect);
            q.append_pair("code_challenge", &challenge);
            q.append_pair("code_challenge_method", "S256");
            q.append_pair("state", &state);
            q.append_pair("resource", &resource);
            if !scopes.is_empty() {
                q.append_pair("scope", &scopes.join(" "));
            }
        }
        self.pending.lock().await.push(Pending {
            name: name.to_string(),
            verifier,
            state,
            resource,
            redirect: redirect.to_string(),
            token_endpoint: meta.token_endpoint,
            client_id,
        });
        Ok(Login {
            url: url.to_string(),
            redirect: redirect.to_string(),
        })
    }

    /// The browser came back. A wrong `state` is not the login we started.
    /// A refusal or a failed exchange is recorded as `failed`; a token that
    /// lists tools is recorded as `signed-in` in both stores.
    pub async fn complete(
        &self,
        store_path: &std::path::Path,
        code: &str,
        state: &str,
        error: Option<&str>,
    ) -> Result<String> {
        // Match the callback to the login it belongs to. A state we never
        // handed out is not a failure of any login; it is a stale callback.
        let pending = {
            let mut all = self.pending.lock().await;
            match all.iter().position(|p| p.state == state) {
                Some(pos) => all.remove(pos),
                None => anyhow::bail!("this callback is not for a login that is still waiting"),
            }
        };
        let store = Store::open(store_path)?;
        if let Some(error) = error {
            store.failed(&pending.name, &pending.resource, error)?;
            anyhow::bail!("the authorization server refused the login: {error}");
        }
        let token = match exchange(&self.http, &pending, code).await {
            Ok(token) => token,
            Err(e) => {
                store.failed(&pending.name, &pending.resource, &e.to_string())?;
                return Err(e);
            }
        };
        let tools = match list_tools(&self.http, &pending.resource, &token.access_token).await {
            Ok(tools) => tools,
            Err(e) => {
                store.failed(&pending.name, &pending.resource, &e.to_string())?;
                return Err(e);
            }
        };
        store.signed_in(
            &config::config_path(),
            &pending.name,
            &pending.resource,
            &token.access_token,
            token.refresh_token.as_deref(),
            token.scope.as_deref(),
            tools.len() as i64,
            expires_at_from(token.expires_in),
            &pending.token_endpoint,
            Some(&pending.client_id),
        )?;
        Ok(pending.name)
    }
}

async fn discover(http: &reqwest::Client, resource: &str) -> Result<(ServerMetadata, Vec<String>)> {
    let urls = resource_metadata_urls(resource)?;
    let mut pr_doc: Option<ProtectedResource> = None;
    let mut challenge_scopes: Vec<String> = Vec::new();
    let mut last_err: Option<anyhow::Error> = None;

    // 1. Path-aware RFC 9728 URL first (1-request fast path for Linear & tests).
    if let Some(primary) = urls.first() {
        match get_json::<ProtectedResource>(http, primary).await {
            Ok(doc) => pr_doc = Some(doc),
            Err(e) => last_err = Some(e),
        }
    }

    // 2. If the path-aware URL failed, probe the MCP endpoint for a 401 `WWW-Authenticate`
    //    challenge carrying RFC 9728 `resource_metadata="..."`.
    if pr_doc.is_none() {
        if let Some(header) = probe_www_authenticate(http, resource).await {
            challenge_scopes = parse_www_authenticate_scope(&header);
            if let Some(advertised) = parse_resource_metadata_header(&header) {
                match get_json::<ProtectedResource>(http, &advertised).await {
                    Ok(doc) => pr_doc = Some(doc),
                    Err(e) => last_err = Some(e),
                }
            }
        }
    }

    // 3. Fall back to root `{origin}/.well-known/oauth-protected-resource`.
    if pr_doc.is_none() {
        for fallback in urls.iter().skip(1) {
            match get_json::<ProtectedResource>(http, fallback).await {
                Ok(doc) => {
                    pr_doc = Some(doc);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
    }

    // 4. Resolve Authorization Server metadata (RFC 8414 + OIDC Discovery 1.0).
    if let Some(doc) = pr_doc {
        let issuer = doc
            .authorization_servers
            .first()
            .cloned()
            .context("the server names no authorization server")?;
        let meta = fetch_authorization_server_metadata(http, &issuer).await?;
        let scopes = if doc.scopes_supported.is_empty() {
            challenge_scopes
        } else {
            doc.scopes_supported
        };
        return Ok((meta, scopes));
    }

    // 5. Legacy MCP (2025-03-26) fallback: authorization server metadata hosted directly at the
    //    resource's origin without RFC 9728 protected-resource JSON.
    let parsed = reqwest::Url::parse(resource).context("server url")?;
    let origin = format!("{}://{}", parsed.scheme(), parsed.authority());
    if let Ok(meta) = fetch_authorization_server_metadata(http, &origin).await {
        return Ok((meta, challenge_scopes));
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("could not discover OAuth metadata")))
}

async fn probe_www_authenticate(http: &reqwest::Client, resource: &str) -> Option<String> {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": protocol::PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": CLIENT_NAME, "version": env!("CARGO_PKG_VERSION")},
        }
    });
    if let Ok(resp) = http
        .post(resource)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", protocol::PROTOCOL_VERSION)
        .json(&body)
        .send()
        .await
    {
        if let Some(val) = resp
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
        {
            return Some(val.to_string());
        }
    }
    let resp = http
        .get(resource)
        .header("accept", "application/json, text/event-stream")
        .send()
        .await
        .ok()?;
    resp.headers()
        .get(reqwest::header::WWW_AUTHENTICATE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

async fn fetch_authorization_server_metadata(
    http: &reqwest::Client,
    issuer: &str,
) -> Result<ServerMetadata> {
    let urls = authorization_server_metadata_urls(issuer);
    let mut last_err: Option<anyhow::Error> = None;
    for url in &urls {
        match get_json::<ServerMetadata>(http, url).await {
            Ok(meta) => return Ok(meta),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no authorization server metadata at {issuer}")))
}

async fn get_json<T: for<'de> Deserialize<'de>>(http: &reqwest::Client, url: &str) -> Result<T> {
    let resp = http
        .get(url)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        anyhow::bail!("{url} returned {status}");
    }
    resp.json().await.with_context(|| format!("reading {url}"))
}

async fn register(http: &reqwest::Client, endpoint: &str, redirect: &str) -> Result<String> {
    let body = serde_json::json!({
        "client_name": CLIENT_NAME,
        "redirect_uris": [redirect],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
        "application_type": "native",
    });
    let resp = http
        .post(endpoint)
        .json(&body)
        .send()
        .await
        .with_context(|| format!("POST {endpoint}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        anyhow::bail!("the authorization server refused to register loom ({status})");
    }
    let registered: ClientRegistration = resp.json().await?;
    Ok(registered.client_id)
}

async fn exchange(http: &reqwest::Client, pending: &Pending, code: &str) -> Result<TokenResponse> {
    let body = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", pending.redirect.as_str()),
        ("client_id", pending.client_id.as_str()),
        ("code_verifier", pending.verifier.as_str()),
        ("resource", pending.resource.as_str()),
    ];
    let resp = http
        .post(&pending.token_endpoint)
        .form(&body)
        .send()
        .await
        .with_context(|| format!("POST {}", pending.token_endpoint))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("token endpoint {status}: {text}");
    }
    Ok(resp.json().await?)
}

async fn list_tools(
    http: &reqwest::Client,
    resource: &str,
    access_token: &str,
) -> Result<Vec<String>> {
    let mut protocol_version = protocol::PROTOCOL_VERSION.to_string();
    let mut session_id: Option<String> = None;

    // Stateful Streamable HTTP MCP servers require `initialize` + `Mcp-Session-Id`
    // before accepting `tools/list`.
    let init_body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": protocol::PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": CLIENT_NAME, "version": env!("CARGO_PKG_VERSION")},
        }
    });
    let init_resp = http
        .post(resource)
        .header("authorization", format!("Bearer {access_token}"))
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", protocol::PROTOCOL_VERSION)
        .json(&init_body)
        .send()
        .await
        .with_context(|| format!("POST {resource} (initialize)"))?;
    let init_status = init_resp.status();
    if init_status == reqwest::StatusCode::UNAUTHORIZED
        || init_status == reqwest::StatusCode::FORBIDDEN
    {
        let text = init_resp.text().await.unwrap_or_default();
        anyhow::bail!("initialize {init_status}: {text}");
    }
    if init_status.is_success() {
        if let Some(sid) = init_resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            session_id = Some(sid.to_string());
        }
        if let Some(ver) = init_resp
            .headers()
            .get("mcp-protocol-version")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            protocol_version = ver.to_string();
        }
        if let Ok(init_text) = init_resp.text().await {
            if let Ok(parsed) = parse_rpc_payload(&init_text) {
                if let Some(ver) = parsed
                    .pointer("/result/protocolVersion")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    protocol_version = ver.to_string();
                }
            }
        }
        // Best-effort `notifications/initialized` to complete stateful handshake.
        let mut notify = http
            .post(resource)
            .header("authorization", format!("Bearer {access_token}"))
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", &protocol_version)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized",
            }));
        if let Some(sid) = &session_id {
            notify = notify.header("mcp-session-id", sid);
        }
        let _ = notify.send().await;
    }

    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {},
    });
    let mut req = http
        .post(resource)
        .header("authorization", format!("Bearer {access_token}"))
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", &protocol_version)
        .json(&body);
    if let Some(sid) = &session_id {
        req = req.header("mcp-session-id", sid);
    }
    let resp = req
        .send()
        .await
        .with_context(|| format!("POST {resource}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("tools/list {status}: {text}");
    }
    let text = resp.text().await?;
    let json = parse_rpc_payload(&text)?;
    if let Some(err) = json.get("error") {
        let msg = err
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown JSON-RPC error");
        anyhow::bail!("tools/list RPC error: {msg}");
    }
    let tools = json["result"]["tools"]
        .as_array()
        .context("tools/list did not return a tools array")?
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_string))
        .collect();
    Ok(tools)
}

/// Extract RFC 9728 `resource_metadata` URL from a `WWW-Authenticate` header.
pub(crate) fn parse_resource_metadata_header(header: &str) -> Option<String> {
    parse_www_auth_param(header, "resource_metadata")
}

/// Extract optional space-separated `scope` values from a `WWW-Authenticate` header.
pub(crate) fn parse_www_authenticate_scope(header: &str) -> Vec<String> {
    parse_www_auth_param(header, "scope")
        .map(|s| s.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default()
}

fn parse_www_auth_param(header: &str, key: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    let needle = format!("{key}=");
    let mut offset = 0usize;
    while let Some(pos) = lower[offset..].find(&needle) {
        let abs = offset + pos;
        let boundary_ok = abs == 0
            || header.as_bytes()[abs - 1].is_ascii_whitespace()
            || header.as_bytes()[abs - 1] == b',';
        let after = abs + needle.len();
        if boundary_ok && after < header.len() {
            let rest = &header[after..];
            if let Some(quoted) = rest.strip_prefix('"') {
                let mut out = String::new();
                let mut escaped = false;
                for ch in quoted.chars() {
                    if escaped {
                        out.push(ch);
                        escaped = false;
                    } else if ch == '\\' {
                        escaped = true;
                    } else if ch == '"' {
                        return (!out.is_empty()).then_some(out);
                    } else {
                        out.push(ch);
                    }
                }
            } else {
                let val: String = rest
                    .chars()
                    .take_while(|c| !c.is_ascii_whitespace() && *c != ',')
                    .collect();
                if !val.is_empty() {
                    return Some(val);
                }
            }
        }
        offset = after;
    }
    None
}

/// RFC 9728 Protected Resource Metadata candidate URLs: path-aware URL first,
/// followed by the origin root fallback when the resource has a non-empty path.
pub(crate) fn resource_metadata_urls(resource: &str) -> Result<Vec<String>> {
    let url = reqwest::Url::parse(resource).context("server url")?;
    let path = url.path().trim_end_matches('/');
    let root = format!("{}://{}", url.scheme(), url.authority());
    let mut out = vec![format!("{root}/.well-known/oauth-protected-resource{path}")];
    if !path.is_empty() {
        out.push(format!("{root}/.well-known/oauth-protected-resource"));
    }
    Ok(out)
}

/// RFC 8414 & OpenID Connect Discovery 1.0 candidate metadata URLs for `issuer`.
pub(crate) fn authorization_server_metadata_urls(issuer: &str) -> Vec<String> {
    let Ok(url) = reqwest::Url::parse(issuer) else {
        let trimmed = issuer.trim_end_matches('/');
        return vec![
            format!("{trimmed}/.well-known/oauth-authorization-server"),
            format!("{trimmed}/.well-known/openid-configuration"),
        ];
    };
    let origin = format!("{}://{}", url.scheme(), url.authority());
    let path = url.path().trim_end_matches('/');
    if path.is_empty() {
        vec![
            format!("{origin}/.well-known/oauth-authorization-server"),
            format!("{origin}/.well-known/openid-configuration"),
        ]
    } else {
        vec![
            format!("{origin}/.well-known/oauth-authorization-server{path}"),
            format!("{origin}/.well-known/openid-configuration{path}"),
            format!("{origin}{path}/.well-known/openid-configuration"),
            format!("{origin}{path}/.well-known/oauth-authorization-server"),
        ]
    }
}

/// Parse a Streamable HTTP JSON-RPC response that may arrive as plain JSON or
/// as Server-Sent Events (`data: ...` frames).
pub(crate) fn parse_rpc_payload(text: &str) -> Result<serde_json::Value> {
    let trimmed = text.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return Ok(serde_json::from_str(trimmed)?);
    }
    let mut events: Vec<serde_json::Value> = Vec::new();
    let mut data_lines: Vec<&str> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            if !data_lines.is_empty() {
                let joined = data_lines.join("\n");
                data_lines.clear();
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(joined.trim()) {
                    events.push(val);
                }
            }
            continue;
        }
        if let Some(data) = line.strip_prefix("data:") {
            data_lines.push(data.trim_start());
        }
    }
    if !data_lines.is_empty() {
        let joined = data_lines.join("\n");
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(joined.trim()) {
            events.push(val);
        }
    }
    if let Some(resp) = events
        .iter()
        .find(|v| v.get("result").is_some() || v.get("error").is_some())
    {
        return Ok(resp.clone());
    }
    if let Some(first) = events.into_iter().next() {
        return Ok(first);
    }
    Ok(serde_json::from_str(trimmed)?)
}

/// How close to `expires_at` a call should refresh first. Refreshing only
/// after a 401 spends a request the server will reject, and a clock that
/// is a little fast would do the same.
const REFRESH_AHEAD_SECS: i64 = 60;

/// Whether a call should refresh before it goes out. A token with no
/// reported expiry is refreshed only after a 401, not on a guess.
pub fn due(expires_at: Option<i64>, now: i64) -> bool {
    match expires_at {
        Some(at) => at - REFRESH_AHEAD_SECS <= now,
        None => false,
    }
}

/// A new token pair from the authorization server. The refresh token is
/// the previous one when the server did not rotate it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refreshed {
    pub access_token: String,
    pub refresh_token: String,
    pub scope: Option<String>,
    pub expires_at: Option<i64>,
}

/// Exchange the stored refresh token. Linear rotates it, so the caller
/// must save `refresh_token` from the result and not reuse the one it
/// posted. A refusal is the caller's to record: this does not touch the
/// database, so two callers cannot both decide the grant is dead.
pub async fn refresh(http: &reqwest::Client, grant: &RefreshGrant) -> Result<Refreshed> {
    let body = [
        ("grant_type", "refresh_token"),
        ("refresh_token", grant.refresh_token.as_str()),
        ("client_id", grant.client_id.as_str()),
    ];
    let resp = http
        .post(&grant.token_endpoint)
        .form(&body)
        .send()
        .await
        .with_context(|| format!("POST {}", grant.token_endpoint))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("refresh {status}: {text}");
    }
    let token: TokenResponse = resp.json().await.context("reading the refresh response")?;
    Ok(Refreshed {
        access_token: token.access_token,
        refresh_token: token
            .refresh_token
            .unwrap_or_else(|| grant.refresh_token.clone()),
        scope: token.scope,
        expires_at: expires_at_from(token.expires_in),
    })
}

/// Unix time the access token stops being accepted, from `expires_in`.
/// `None` when the token endpoint did not say, so the page can show that
/// rather than a time loom invented.
fn expires_at_from(expires_in: Option<i64>) -> Option<i64> {
    let seconds = expires_in.filter(|n| *n > 0)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    Some(now.saturating_add(seconds))
}

fn random_b64(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    let mut file = std::fs::File::open("/dev/urandom").expect("urandom");
    std::io::Read::read_exact(&mut file, &mut buf).expect("urandom");
    URL_SAFE_NO_PAD.encode(buf)
}

/// The bearer a signed-in server sends, read from the config the daemon
/// reloaded. Absent until a login finishes.
pub fn bearer_of(cfg: &Config, name: &str) -> Option<String> {
    Store::configured_bearer(cfg, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(endpoint: &str) -> RefreshGrant {
        RefreshGrant {
            client_id: "client-1".into(),
            refresh_token: "refresh-1".into(),
            token_endpoint: endpoint.into(),
            expires_at: Some(1_000),
        }
    }

    #[test]
    fn a_token_inside_the_minute_is_due_and_one_beyond_it_is_not() {
        assert!(due(Some(1_060), 1_000));
        assert!(due(Some(1_000), 1_000));
        assert!(!due(Some(1_061), 1_000));
        assert!(!due(None, 1_000));
    }

    #[test]
    fn parses_www_authenticate_resource_metadata_and_scopes() {
        let hdr = r#"Bearer realm="mcp", resource_metadata="https://auth.example.com/.well-known/oauth-protected-resource/v1", scope="mcp:read mcp:write""#;
        assert_eq!(
            parse_resource_metadata_header(hdr).as_deref(),
            Some("https://auth.example.com/.well-known/oauth-protected-resource/v1")
        );
        assert_eq!(
            parse_www_authenticate_scope(hdr),
            vec!["mcp:read", "mcp:write"]
        );

        let unquoted = "Bearer RESOURCE_METADATA=https://example.test/meta";
        assert_eq!(
            parse_resource_metadata_header(unquoted).as_deref(),
            Some("https://example.test/meta")
        );
        assert_eq!(parse_resource_metadata_header("Bearer realm=\"x\""), None);
    }

    #[test]
    fn builds_rfc9728_and_oidc_fallback_metadata_urls() {
        assert_eq!(
            resource_metadata_urls("https://deployhub.example.com/api/v1/openapi/mcp").unwrap(),
            vec![
                "https://deployhub.example.com/.well-known/oauth-protected-resource/api/v1/openapi/mcp",
                "https://deployhub.example.com/.well-known/oauth-protected-resource",
            ]
        );
        assert_eq!(
            resource_metadata_urls("https://example.com").unwrap(),
            vec!["https://example.com/.well-known/oauth-protected-resource"]
        );

        assert_eq!(
            authorization_server_metadata_urls("https://idp.example.com"),
            vec![
                "https://idp.example.com/.well-known/oauth-authorization-server",
                "https://idp.example.com/.well-known/openid-configuration",
            ]
        );
        assert_eq!(
            authorization_server_metadata_urls("https://idp.example.com/realms/corp/"),
            vec![
                "https://idp.example.com/.well-known/oauth-authorization-server/realms/corp",
                "https://idp.example.com/.well-known/openid-configuration/realms/corp",
                "https://idp.example.com/realms/corp/.well-known/openid-configuration",
                "https://idp.example.com/realms/corp/.well-known/oauth-authorization-server",
            ]
        );
    }

    #[test]
    fn parses_plain_json_and_multi_event_sse_rpc_payloads() {
        let plain = r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"a"}]}}"#;
        assert_eq!(
            parse_rpc_payload(plain).unwrap()["result"]["tools"][0]["name"],
            "a"
        );

        let sse = ": keepalive\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\"}\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\ndata: \"result\":{\"tools\":[{\"name\":\"from-sse\"}]}}\n\n";
        assert_eq!(
            parse_rpc_payload(sse).unwrap()["result"]["tools"][0]["name"],
            "from-sse"
        );
    }

    #[tokio::test]
    async fn a_refresh_posts_the_grant_and_keeps_an_unrotated_refresh_token() {
        let (url, hits) =
            token_endpoint(200, r#"{"access_token":"access-2","expires_in":3600}"#).await;
        let got = refresh(&reqwest::Client::new(), &grant(&url))
            .await
            .unwrap();
        assert_eq!(got.access_token, "access-2");
        assert_eq!(got.refresh_token, "refresh-1");
        assert!(got.expires_at.is_some());
        let posted = hits.lock().unwrap().clone();
        assert!(posted.contains("grant_type=refresh_token"), "{posted}");
        assert!(posted.contains("refresh_token=refresh-1"), "{posted}");
        assert!(posted.contains("client_id=client-1"), "{posted}");
    }

    #[tokio::test]
    async fn a_rotated_refresh_token_replaces_the_one_that_was_posted() {
        let (url, _) = token_endpoint(
            200,
            r#"{"access_token":"access-2","refresh_token":"refresh-2","expires_in":3600}"#,
        )
        .await;
        let got = refresh(&reqwest::Client::new(), &grant(&url))
            .await
            .unwrap();
        assert_eq!(got.refresh_token, "refresh-2");
    }

    #[tokio::test]
    async fn a_refused_refresh_names_the_status_and_the_error() {
        let (url, _) = token_endpoint(400, r#"{"error":"invalid_grant"}"#).await;
        let err = refresh(&reqwest::Client::new(), &grant(&url))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("400"), "{err}");
        assert!(err.contains("invalid_grant"), "{err}");
    }

    /// One POST, answered with a fixed status and body. The body of the
    /// request is kept so a test can see the form that was posted.
    async fn token_endpoint(
        status: u16,
        body: &'static str,
    ) -> (String, std::sync::Arc<std::sync::Mutex<String>>) {
        use tokio::io::AsyncReadExt;
        use tokio::io::AsyncWriteExt;
        let hits = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let recorded = hits.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let text = String::from_utf8_lossy(&buf[..n]);
            let form = text.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
            *recorded.lock().unwrap() = form;
            let bytes = body.as_bytes();
            let resp = format!(
                "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                bytes.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.write_all(bytes).await;
        });
        (format!("http://{addr}/token"), hits)
    }
}
