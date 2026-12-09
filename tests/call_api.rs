//! `POST /api/call`, the route `loom call` uses, against Python fakes.
//!
//! Each fake appends every method it receives to `<dir>/<name>.log`, so a
//! test can see which servers started and how often a list or call was
//! sent.

use std::path::Path;
use std::path::PathBuf;

use serde_json::json;
use serde_json::Value;

const FAKE: &str = r#"
import json, os, sys
name, logdir, mode = sys.argv[1], sys.argv[2], sys.argv[3]
log = open(os.path.join(logdir, name + ".log"), "a")
lists = 0
def reply(i, result):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": i, "result": result}) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    log.write(method + "\n"); log.flush()
    if "id" not in msg:
        continue
    if method == "initialize":
        reply(msg["id"], {"protocolVersion": "2025-06-18", "serverInfo": {"name": name, "version": "1"}})
    elif method == "tools/list":
        lists += 1
        props = {"q": {"type": "string"}}
        # "grows": the second list has --limit, and nothing announces it.
        if mode == "grows" and lists > 1:
            props["limit"] = {"type": "integer"}
        # "swaps": --limit becomes --cursor on the second list, unannounced.
        if mode == "swaps":
            props["limit" if lists == 1 else "cursor"] = {"type": "integer"}
        reply(msg["id"], {"tools": [{"name": "x", "inputSchema": {"type": "object", "properties": props}}]})
    elif method == "tools/call":
        args = msg["params"].get("arguments") or {}
        if mode == "rejects":
            reply(msg["id"], {"content": [{"type": "text", "text": "no"}], "isError": True})
        else:
            reply(msg["id"], {"content": [{"type": "text", "text": name + ":" + json.dumps(args, sort_keys=True)}], "isError": False})
    else:
        reply(msg["id"], {})
"#;

struct Fixture {
    dir: PathBuf,
    pool: std::sync::Arc<loom::Pool>,
}

impl Fixture {
    async fn new(test: &str, servers: &[(&str, &str)]) -> Self {
        let dir = std::env::temp_dir().join(format!("loom-call-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("fake.py");
        std::fs::write(&fake, FAKE).unwrap();
        let mut cfg = loom::config::Config::default();
        for (name, mode) in servers {
            let mut server = loom::config::ServerConfig::blank();
            server.name = name.to_string();
            server.command = Some("python3".into());
            server.args = vec![
                fake.display().to_string(),
                name.to_string(),
                dir.display().to_string(),
                mode.to_string(),
            ];
            server.validate().unwrap();
            cfg.servers.push(server);
        }
        let pool = loom::Pool::start(&cfg, &dir).await;
        Self { dir, pool }
    }

    async fn call(&self, server: &str, tool: &str, argv: &[&str]) -> (u16, Value) {
        let body = json!({"server": server, "tool": tool, "argv": argv});
        loom::control::call(&self.pool, &serde_json::to_vec(&body).unwrap()).await
    }

    fn log(&self, server: &str) -> Option<Vec<String>> {
        let text = std::fs::read_to_string(log_path(&self.dir, server)).ok()?;
        Some(text.lines().map(str::to_string).collect())
    }

    fn count(&self, server: &str, method: &str) -> usize {
        self.log(server)
            .unwrap_or_default()
            .iter()
            .filter(|m| *m == method)
            .count()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn log_path(dir: &Path, server: &str) -> PathBuf {
    dir.join(format!("{server}.log"))
}

#[tokio::test]
async fn a_call_to_one_server_does_not_start_another() {
    let f = Fixture::new("one", &[("a", "plain"), ("b", "plain")]).await;
    let (status, body) = f.call("a", "x", &["--q", "hi"]).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["content"][0]["text"], r#"a:{"q": "hi"}"#);
    assert_eq!(f.count("a", "tools/call"), 1);
    assert!(f.log("b").is_none(), "b was started: {:?}", f.log("b"));
}

#[tokio::test]
async fn a_refusal_re_lists_first() {
    let f = Fixture::new("relist", &[("docs", "grows")]).await;
    // The first list has no --limit. The backend gained it without saying
    // so; the re-list finds it and the call goes through.
    let (status, body) = f.call("docs", "x", &["--q", "a", "--limit", "3"]).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["result"]["content"][0]["text"],
        r#"docs:{"limit": 3, "q": "a"}"#
    );
    assert_eq!(f.count("docs", "tools/list"), 2);
    // A flag no list has is refused, and only after a list made for it.
    let (status, body) = f.call("docs", "x", &["--limt", "3"]).await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["kind"], "unknown_flag");
    assert_eq!(body["flag"], "limt");
    assert_eq!(body["suggest"], "limit");
    assert_eq!(f.count("docs", "tools/list"), 3);
    assert_eq!(
        f.count("docs", "tools/call"),
        1,
        "a refused call never reaches the backend"
    );
}

#[tokio::test]
async fn a_removed_flag_says_removed_and_help_marks_the_new_one() {
    let f = Fixture::new("swaps", &[("docs", "swaps")]).await;
    // A refusal re-lists, and the re-list finds --limit gone and --cursor new.
    let (status, body) = f.call("docs", "x", &["--bogus"]).await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["removed"], false);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("the flags are --cursor, --q"),
        "{body}"
    );

    let (status, body) = f.call("docs", "x", &["--limit", "3"]).await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["kind"], "unknown_flag");
    assert_eq!(body["flag"], "limit");
    assert_eq!(body["removed"], true);
    assert_eq!(body["suggest"], Value::Null);
    let error = body["error"].as_str().unwrap();
    assert!(
        error.contains("--limit was removed from the schema at "),
        "{body}"
    );

    let (status, body) = f.call("docs", "x", &["--help"]).await;
    assert_eq!(status, 200, "{body}");
    let help = body["help"].as_str().unwrap();
    let cursor = help.lines().find(|l| l.contains("--cursor")).unwrap();
    assert!(cursor.contains("new since"), "{help}");
    assert!(
        !help
            .lines()
            .find(|l| l.contains("--q "))
            .unwrap()
            .contains("new since"),
        "{help}"
    );
    assert_eq!(f.count("docs", "tools/call"), 0);
}

#[tokio::test]
async fn a_rejected_call_is_not_resent() {
    // The schema diff on a rejection is the pool's (step 2); this pins the
    // half that is loom's here: the result comes back once, as isError.
    let f = Fixture::new("rejects", &[("docs", "rejects")]).await;
    let (status, body) = f.call("docs", "x", &["--q", "a"]).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["isError"], true);
    assert_eq!(f.count("docs", "tools/call"), 1);
}

#[tokio::test]
async fn a_server_whose_name_has_the_separator_resolves() {
    let f = Fixture::new("sep", &[("a", "plain"), ("a__b", "plain")]).await;
    let (status, body) = f.call("a__b", "x", &[]).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["content"][0]["text"], "a__b:{}");
    assert!(f.log("a").is_none(), "a was started for a call to a__b");
}

#[tokio::test]
async fn an_unknown_tool_names_what_is_served() {
    let f = Fixture::new("unknown", &[("docs", "plain")]).await;
    let (status, body) = f.call("docs", "nope", &[]).await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["serving"], json!(["docs x"]));
    assert_eq!(f.count("docs", "tools/list"), 2, "refused after a re-list");
    let (status, _) = f.call("nobody", "x", &[]).await;
    assert_eq!(status, 404);
}
