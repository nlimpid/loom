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
    let url = resource_metadata_url(resource)?;
    let doc: ProtectedResource = get_json(http, &url).await?;
    let issuer = doc
        .authorization_servers
        .first()
        .cloned()
        .context("the server names no authorization server")?;
    let meta: ServerMetadata = get_json(http, &metadata_url(&issuer)).await?;
    Ok((meta, doc.scopes_supported))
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
    let body = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let resp = http
        .post(resource)
        .header("authorization", format!("Bearer {access_token}"))
        .header("accept", "application/json, text/event-stream")
        .json(&body)
        .send()
        .await
        .with_context(|| format!("POST {resource}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("tools/list {status}: {text}");
    }
    let text = resp.text().await?;
    let json: serde_json::Value =
        if let Some(data) = text.lines().find_map(|l| l.strip_prefix("data:")) {
            serde_json::from_str(data.trim())?
        } else {
            serde_json::from_str(&text)?
        };
    let tools = json["result"]["tools"]
        .as_array()
        .context("tools/list did not return a tools array")?
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_string))
        .collect();
    Ok(tools)
}

/// The path-aware metadata URL, which is where Linear and the spec's own
/// examples serve it: the well-known path, then the resource path.
fn resource_metadata_url(resource: &str) -> Result<String> {
    let url = reqwest::Url::parse(resource).context("server url")?;
    let path = url.path().trim_end_matches('/');
    let root = format!("{}://{}", url.scheme(), url.authority());
    Ok(format!("{root}/.well-known/oauth-protected-resource{path}"))
}

fn metadata_url(issuer: &str) -> String {
    format!(
        "{}/.well-known/oauth-authorization-server",
        issuer.trim_end_matches('/')
    )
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
