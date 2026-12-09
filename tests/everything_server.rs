//! A real backend, not a script written for this test.
//!
//! `@modelcontextprotocol/server-everything` is the reference server the MCP
//! project publishes for people building clients. It needs no token. This
//! test points loom at the installed package the way a user would
//! (`loom server add everything -- npx -y @modelcontextprotocol/server-everything`)
//! and checks the three things the daemon claims to do with a backend:
//! list its tools under `<server>__<tool>`, call one, and forward the
//! `notifications/tools/list_changed` the server sends when asked.
//!
//! The package is not fetched here. Set `LOOM_EVERYTHING` to the `node`
//! entry of an already installed copy, or install it once and let the
//! lookup below find it:
//!
//! ```sh
//! npm install -g @modelcontextprotocol/server-everything@2.4.1
//! ```
//!
//! Without it the test is skipped, so `cargo test` still passes on a
//! machine that has never talked to npm.

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use serde_json::json;

const PACKAGE: &str = "@modelcontextprotocol/server-everything";
/// The version this test was run against. A newer install is still the
/// same server; the assertions below check names and text the server has
/// kept since it started advertising `trigger-list-changed`.
const PINNED: &str = "2.4.1";

fn installed_entry() -> Option<(PathBuf, PathBuf)> {
    if let Some(entry) = std::env::var_os("LOOM_EVERYTHING") {
        let entry = PathBuf::from(entry);
        if entry.is_file() {
            let node =
                PathBuf::from(std::env::var_os("LOOM_NODE").unwrap_or_else(|| "node".into()));
            return Some((node, entry));
        }
    }
    let node = which("node")?;
    // `npm root -g` is where `npm install -g` puts the package. A prefix
    // install (what CI should use) is the same layout under that root.
    let root = Command::new("npm")
        .args(["root", "-g"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let root = String::from_utf8(root.stdout).ok()?;
    let entry = PathBuf::from(root.trim())
        .join(PACKAGE)
        .join("dist")
        .join("index.js");
    entry.is_file().then_some((node, entry))
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| {
        let candidate = dir.join(name);
        candidate.is_file().then_some(candidate)
    })
}

fn config_for(node: &Path, entry: &Path) -> loom::config::Config {
    use loom::config::Config;
    use loom::config::ServerConfig;
    let mut server = ServerConfig::blank();
    server.name = "everything".into();
    server.command = Some(node.display().to_string());
    server.args = vec![entry.display().to_string(), "stdio".into()];
    server.about = Some(format!("{PACKAGE} {PINNED}"));
    Config {
        call_secs: 30,
        servers: vec![server],
        ..Config::default()
    }
}

#[tokio::test]
async fn official_everything_server_lists_calls_and_notifies() {
    let Some((node, entry)) = installed_entry() else {
        eprintln!(
            "skipping: {PACKAGE} is not installed. \
             `npm install -g {PACKAGE}@{PINNED}`, or set LOOM_EVERYTHING to its dist/index.js"
        );
        return;
    };

    let dir = std::env::temp_dir().join(format!("loom-everything-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let pool = loom::Pool::start(&config_for(&node, &entry), &dir).await;
    let mut bus = pool.subscribe();

    let listed = pool.list_all().await;
    let echo = listed.iter().find(|t| t.tool == "echo");
    assert!(
        echo.is_some(),
        "{PACKAGE} did not list an echo tool; got {}",
        listed
            .iter()
            .map(|t| t.router_name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    let echo = echo.unwrap();
    assert_eq!(echo.router_name, "everything__echo");
    let schema = echo.spec.input_schema.as_ref().expect("echo input schema");
    assert_eq!(
        schema["type"], "object",
        "the backend's own schema, not one loom wrote"
    );
    assert_eq!(schema["properties"]["message"]["type"], "string");
    assert!(
        schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "message"),
        "echo requires message: {schema}"
    );
    assert!(
        listed
            .iter()
            .any(|t| t.router_name == "everything__trigger-list-changed"),
        "the reference server's trigger-list-changed tool was not exposed"
    );

    let echoed = pool
        .call("everything__echo", json!({"message": "from loom"}))
        .await
        .expect("tools/call echo");
    assert_eq!(echoed["content"][0]["text"], "Echo: from loom");

    let triggered = pool
        .call("everything__trigger-list-changed", json!({"list": "tools"}))
        .await
        .expect("tools/call trigger-list-changed");
    assert_eq!(
        triggered["content"][0]["text"],
        "Sent notifications/tools/list_changed"
    );

    let notice = tokio::time::timeout(Duration::from_secs(10), bus.recv())
        .await
        .expect("the server's list_changed did not reach the pool in 10s")
        .expect("schema bus closed");
    assert_eq!(notice.server, "everything");
    assert!(
        notice
            .tools
            .iter()
            .any(|t| t.router_name == "everything__echo"),
        "the notice should carry the server's tools, so a client can refresh from it"
    );

    // The server announces the change without changing the list. The next
    // list must still be that list, not an empty cache left behind by the drop.
    let again = pool.list_all().await;
    assert!(again.iter().any(|t| t.router_name == "everything__echo"));

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
