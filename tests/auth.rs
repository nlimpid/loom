//! Every way a token-requiring MCP server takes a credential, exercised
//! through loom rather than described.
//!
//! The MCP authorization spec (2025-06-18, which is the version loom
//! speaks, and 2026-07-28 after it) draws one line: an HTTP server takes
//! `Authorization: Bearer <token>` on every request, and a stdio server
//! takes its credential from the environment instead. Widely used servers
//! add two more shapes on top of that line. Sentry's remote server keeps
//! `Bearer` for its own OAuth tokens and takes an upstream token as
//! `Authorization: Sentry-Bearer <token>`. DomainTools takes an API key in
//! `X-Api-Key`, not in `Authorization` at all.
//!
//! None of these need a real account to prove the credential arrived. Each
//! server names the failure itself: GitHub and Linear say which header was
//! missing or rejected, Sentry accepts the session and rejects the token
//! inside the tool call, DomainTools names the bad header. The stdio case
//! is a small server in this file, because no published stdio server will
//! tell a test the value of an environment variable it was given.

use std::io::Write;

use loom::config::Config;
use loom::config::ServerConfig;
use loom::config::Transport;

const GITHUB: &str = "https://api.githubcopilot.com/mcp/";
const LINEAR: &str = "https://mcp.linear.app/mcp";
const SENTRY: &str = "https://mcp.sentry.dev/mcp";
const DOMAINTOOLS: &str = "https://api.domaintools.com/v1/mcp";

fn http(name: &str, url: &str, headers: &[(&str, &str)]) -> ServerConfig {
    let mut server = ServerConfig::blank();
    server.name = name.into();
    server.transport = Transport::Http;
    server.url = Some(url.into());
    for (k, v) in headers {
        server.headers.insert((*k).into(), (*v).into());
    }
    server
}

async fn pool_of(server: ServerConfig) -> std::sync::Arc<loom::Pool> {
    let cfg = Config {
        call_secs: 25,
        servers: vec![server],
        ..Config::default()
    };
    // Each test gets its own state directory, so none writes into the
    // user's and parallel tests do not share one.
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("loom-auth-state-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    loom::Pool::start(&cfg, &dir).await
}

async fn failure(server: ServerConfig) -> String {
    let pool = pool_of(server).await;
    let failed = pool.list_failures().await;
    pool.shutdown().await;
    assert_eq!(
        failed.len(),
        1,
        "expected the one server to refuse, got {failed:?}"
    );
    failed.into_iter().next().unwrap().1
}

#[tokio::test]
async fn github_names_a_missing_bearer_token() {
    let reason = failure(http("github", GITHUB, &[])).await;
    assert!(
        reason.contains("401") && reason.contains("No access token was provided"),
        "GitHub's own 401, not a transport error: {reason}"
    );
    assert!(
        reason.contains("WWW-Authenticate")
            || reason.contains("www-authenticate")
            || reason.contains("Bearer "),
        "the challenge is the spec's WWW-Authenticate, and it has to survive the proxy: {reason}"
    );
}

#[tokio::test]
async fn github_rejects_a_bearer_token_it_did_not_issue() {
    let reason = failure(http(
        "github",
        GITHUB,
        &[("Authorization", "Bearer ghp_loomtestinvalid")],
    ))
    .await;
    assert!(
        reason.contains("invalid_token") && reason.contains("401"),
        "a refused token is a different error from a missing one: {reason}"
    );
}

#[tokio::test]
async fn linear_takes_an_api_key_as_a_bearer_token() {
    // Linear documents one header for both its OAuth access tokens and its
    // API keys. A value that is neither comes back as invalid_token, with
    // the same WWW-Authenticate a missing credential gets.
    let missing = failure(http("linear", LINEAR, &[])).await;
    assert!(missing.contains("401"), "{missing}");
    assert!(
        missing.contains(
            "resource_metadata=\"https://mcp.linear.app/.well-known/oauth-protected-resource/mcp\""
        ),
        "Linear points a client that has no token at its protected-resource metadata: {missing}"
    );

    let rejected = failure(http(
        "linear",
        LINEAR,
        &[("Authorization", "Bearer lin_api_loomtestinvalid")],
    ))
    .await;
    assert!(
        rejected.contains("invalid_token"),
        "an API key in the bearer header is checked, not ignored: {rejected}"
    );
    assert_ne!(
        missing, rejected,
        "missing and rejected must not collapse into one error"
    );
}

#[tokio::test]
async fn sentry_takes_an_upstream_token_as_sentry_bearer() {
    // `Bearer` on this host is Sentry's own OAuth. An upstream token uses a
    // different scheme in the same header, and the server answers the
    // session before it judges the token: tools/list succeeds, and the
    // rejection arrives as the tool result of `whoami`.
    let pool = pool_of(http(
        "sentry",
        SENTRY,
        &[("Authorization", "Sentry-Bearer not-a-real-token")],
    ))
    .await;
    let failed = pool.list_failures().await;
    assert!(
        failed.is_empty(),
        "Sentry lists before it checks the token: {failed:?}"
    );
    let listed = pool.list_all().await;
    assert!(
        listed.iter().any(|t| t.router_name == "sentry__whoami"),
        "whoami was not exposed: {}",
        listed
            .iter()
            .map(|t| t.router_name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );

    let who = pool
        .call("sentry__whoami", serde_json::json!({}))
        .await
        .expect("whoami call");
    let text = who["content"][0]["text"].as_str().unwrap_or("");
    assert_eq!(
        who["isError"], true,
        "a bad Sentry-Bearer is a tool error, not a transport error: {who}"
    );
    assert!(
        text.contains("Sentry-Bearer") && text.contains("401"),
        "the rejection must name Sentry-Bearer, not just say unauthorized: {text}"
    );
    pool.shutdown().await;
}

#[tokio::test]
async fn domaintools_takes_an_api_key_outside_authorization() {
    let reason = failure(http(
        "domaintools",
        DOMAINTOOLS,
        &[("X-Api-Key", "loom-test-not-a-key")],
    ))
    .await;
    assert!(
        reason.contains("401") && reason.to_ascii_lowercase().contains("x-api-key"),
        "DomainTools names the header it checked, which is not Authorization: {reason}"
    );
}

/// A stdio server that answers only when `LOOM_TOKEN` is exactly the value
/// it was written with. Anything else is an initialize error naming what
/// was wrong, so a test can see whether loom passed the environment.
fn gated_script(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("gated.mjs");
    let mut file = std::fs::File::create(&path).unwrap();
    write!(file, "{}", include_str!("gated.mjs")).unwrap();
    path
}

fn gated(node: &str, script: &std::path::Path, token: Option<&str>) -> ServerConfig {
    let mut server = ServerConfig::blank();
    server.name = "gated".into();
    server.command = Some(node.into());
    server.args = vec![script.display().to_string()];
    if let Some(token) = token {
        server.env.insert("LOOM_TOKEN".into(), token.into());
    }
    server
}

#[tokio::test]
async fn a_stdio_server_gets_its_token_from_the_environment() {
    let node = match which("node") {
        Some(node) => node,
        None => {
            eprintln!("skipping: no node on PATH");
            return;
        }
    };
    let dir = std::env::temp_dir().join(format!("loom-auth-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = gated_script(&dir);

    let missing = failure(gated(&node, &script, None)).await;
    assert!(
        missing.contains("token missing"),
        "no env forwarded would look the same, so the server names it: {missing}"
    );

    let rejected = failure(gated(&node, &script, Some("wrong"))).await;
    assert!(
        rejected.contains("token rejected"),
        "a wrong value arrived, which is not the same as no value: {rejected}"
    );

    let pool = pool_of(gated(&node, &script, Some("right-token"))).await;
    let listed = pool.list_all().await;
    assert!(
        listed.iter().any(|t| t.router_name == "gated__ping"),
        "the right env value must let the server list: {listed:?}, failures {:?}",
        pool.list_failures().await
    );
    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

fn which(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| {
        let candidate = dir.join(name);
        candidate.is_file().then(|| candidate.display().to_string())
    })
}
