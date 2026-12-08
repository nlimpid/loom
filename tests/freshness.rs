//! When the pool trusts a cached `tools/list`, and when it asks again.
//!
//! The fake reads its schema from a file on every `tools/list` and every
//! call, so a test changes the schema without the backend saying so. It
//! logs each start and each request, which is how a test counts dials and
//! re-lists.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::json;

const FAKE: &str = r#"
import json, os, sys
home = sys.argv[1]
log = open(os.path.join(home, "log"), "a", buffering=1)
log.write("start %d\n" % os.getpid())
if os.path.exists(os.path.join(home, "fail")):
    sys.exit(1)
def schema():
    with open(os.path.join(home, "schema.json")) as f:
        return json.load(f)
def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if "id" not in msg:
        continue
    i, method = msg["id"], msg.get("method")
    params = msg.get("params") or {}
    log.write(("%s %s" % (method, params.get("name", ""))).strip() + "\n")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": i, "result": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": i, "result": {"tools": [{"name": "search", "description": "find", "inputSchema": schema()}]}})
    elif method == "tools/call":
        if params.get("name") == "crash":
            os._exit(1)
        if params.get("name") == "announce":
            send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
            send({"jsonrpc": "2.0", "id": i, "result": {"content": [{"type": "text", "text": "announced"}], "isError": False}})
            continue
        args = params.get("arguments") or {}
        missing = [k for k in schema().get("required", []) if k not in args]
        if missing:
            send({"jsonrpc": "2.0", "id": i, "error": {"code": -32602, "message": "missing " + ",".join(missing)}})
        else:
            send({"jsonrpc": "2.0", "id": i, "result": {"content": [{"type": "text", "text": "ok"}], "isError": False}})
    else:
        send({"jsonrpc": "2.0", "id": i, "result": {}})
"#;

struct Fake {
    dir: PathBuf,
}

impl Fake {
    fn new(test: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("loom-fresh-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("fake.py"), FAKE).unwrap();
        let fake = Self { dir };
        fake.schema(&["q"]);
        fake
    }

    /// Make `required` the schema's required properties, without telling
    /// anyone.
    fn schema(&self, required: &[&str]) {
        let properties: serde_json::Map<_, _> = required
            .iter()
            .map(|k| (k.to_string(), json!({"type": "string"})))
            .collect();
        let schema = json!({"type": "object", "properties": properties, "required": required});
        std::fs::write(self.dir.join("schema.json"), schema.to_string()).unwrap();
    }

    fn config(&self, edit: impl FnOnce(&mut loom::config::Config)) -> loom::config::Config {
        let mut cfg = loom::test_config(&self.dir.join("fake.py"));
        cfg.servers[0].args.push(self.dir.display().to_string());
        cfg.call_secs = 5;
        edit(&mut cfg);
        cfg
    }

    fn log(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn count(&self, prefix: &str) -> usize {
        self.log().iter().filter(|l| l.starts_with(prefix)).count()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn required_of(tools: &[loom::ExposedTool]) -> serde_json::Value {
    tools[0].spec.input_schema.as_ref().unwrap()["required"].clone()
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..100 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for {what}");
}

fn alive(pid: &str) -> bool {
    // Signal 0 asks whether the process exists. `/proc/<pid>` is Linux
    // only, so a test that read it failed on macOS every run. An exited
    // child stays visible until it is reaped, so reap first and ask again:
    // a zombie is not a running server.
    let Ok(pid) = pid.parse::<i32>() else {
        return false;
    };
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
            fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
        }
        const WNOHANG: i32 = 1;
        unsafe {
            waitpid(pid, std::ptr::null_mut(), WNOHANG);
            kill(pid, 0) == 0
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

#[tokio::test]
async fn a_silent_schema_change_is_noticed_after_revalidate_secs() {
    let fake = Fake::new("silent");
    let pool = loom::Pool::start(&fake.config(|c| c.revalidate_secs = 1), &fake.dir).await;
    let mut bus = pool.subscribe();
    assert_eq!(required_of(&pool.list_all().await), json!(["q"]));

    fake.schema(&["q", "limit"]);
    pool.call("docs__search", json!({"q": "x", "limit": "1"}))
        .await
        .unwrap();
    assert_eq!(
        fake.count("tools/list"),
        1,
        "a list younger than revalidateSecs is not asked again"
    );

    tokio::time::sleep(Duration::from_millis(1100)).await;
    pool.call("docs__search", json!({"q": "x", "limit": "1"}))
        .await
        .unwrap();
    let notice = tokio::time::timeout(Duration::from_secs(5), bus.recv())
        .await
        .expect("a notice after the background re-list")
        .unwrap();
    assert_eq!(notice.server, "docs");
    assert_eq!(required_of(&notice.tools), json!(["q", "limit"]));
    assert_eq!(required_of(&pool.list_all().await), json!(["q", "limit"]));
    pool.shutdown().await;
}

#[tokio::test]
async fn a_list_does_not_start_a_stopped_server() {
    let fake = Fake::new("stopped");
    let pool = loom::Pool::start(&fake.config(|c| c.idle_secs = 1), &fake.dir).await;
    assert_eq!(pool.list_all().await.len(), 1);
    let pid = fake.log()[0].trim_start_matches("start ").to_string();

    // The sweep runs every five seconds.
    until("the idle sweep to stop the backend", || !alive(&pid)).await;
    let listed = pool.list_all().await;
    assert_eq!(listed.len(), 1, "the cached list still answers");
    assert_eq!(
        fake.count("start"),
        1,
        "and the server was not started for it: {:?}",
        fake.log()
    );

    pool.call("docs__search", json!({"q": "x"})).await.unwrap();
    assert_eq!(fake.count("start"), 2, "a call starts it");
    pool.shutdown().await;
}

#[tokio::test]
async fn a_call_after_a_restart_is_checked_against_the_new_schema() {
    let fake = Fake::new("restart");
    let pool = loom::Pool::start(&fake.config(|_| {}), &fake.dir).await;
    let mut bus = pool.subscribe();
    assert_eq!(required_of(&pool.list_all().await), json!(["q"]));

    assert!(pool.call("docs__crash", json!({})).await.is_err());
    fake.schema(&["q", "limit"]);
    pool.call("docs__search", json!({"q": "x", "limit": "1"}))
        .await
        .unwrap();

    let log = fake.log();
    let restart = log.iter().rposition(|l| l.starts_with("start")).unwrap();
    assert_eq!(
        &log[restart + 1..],
        ["initialize", "tools/list", "tools/call search"],
        "the new process is listed before the call reaches it"
    );
    let notice = tokio::time::timeout(Duration::from_secs(2), bus.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(required_of(&notice.tools), json!(["q", "limit"]));
    pool.shutdown().await;
}

#[tokio::test]
async fn a_crashed_backend_is_started_again_on_the_next_call() {
    let fake = Fake::new("crash");
    let pool = loom::Pool::start(&fake.config(|_| {}), &fake.dir).await;
    pool.call("docs__search", json!({"q": "x"})).await.unwrap();
    assert!(pool.call("docs__crash", json!({})).await.is_err());

    // Well inside callSecs: the dead connection is not waited on.
    let again = tokio::time::timeout(
        Duration::from_secs(3),
        pool.call("docs__search", json!({"q": "x"})),
    )
    .await
    .expect("the next call does not wait on the dead process");
    assert_eq!(again.unwrap()["content"][0]["text"], "ok");
    assert_eq!(fake.count("start"), 2);
    pool.shutdown().await;
}

#[tokio::test]
async fn a_failing_server_is_not_dialed_again_within_retry_secs() {
    let fake = Fake::new("failing");
    std::fs::write(fake.dir.join("fail"), "").unwrap();
    let pool = loom::Pool::start(&fake.config(|c| c.retry_secs = 60), &fake.dir).await;

    assert!(pool.list_all().await.is_empty());
    let failed = pool.list_failures().await;
    assert_eq!(failed.len(), 1, "the reason is still reported: {failed:?}");
    assert!(pool.list_all().await.is_empty());
    assert_eq!(fake.count("start"), 1, "two lists, one dial");

    std::fs::remove_file(fake.dir.join("fail")).unwrap();
    pool.call("docs__search", json!({"q": "x"})).await.unwrap();
    assert_eq!(fake.count("start"), 2, "a call tries anyway");
    assert_eq!(pool.list_all().await.len(), 1);
    pool.shutdown().await;
}

#[tokio::test]
async fn two_calls_cause_one_re_list() {
    let fake = Fake::new("two");
    let pool = loom::Pool::start(&fake.config(|_| {}), &fake.dir).await;
    pool.list_all().await;
    assert!(pool.call("docs__crash", json!({})).await.is_err());

    let (a, b) = tokio::join!(
        pool.call("docs__search", json!({"q": "a"})),
        pool.call("docs__search", json!({"q": "b"})),
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(
        fake.count("tools/list"),
        2,
        "one list before the crash, one after: {:?}",
        fake.log()
    );
    pool.shutdown().await;
}

#[tokio::test]
async fn a_rejected_call_carries_the_schema_change() {
    let fake = Fake::new("rejected");
    let pool = loom::Pool::start(&fake.config(|_| {}), &fake.dir).await;
    pool.list_all().await;
    fake.schema(&["q", "limit"]);
    // Older than the two seconds under which a list is not asked again.
    tokio::time::sleep(Duration::from_millis(2100)).await;

    let result = pool.call("docs__search", json!({"q": "x"})).await.unwrap();
    assert_eq!(result["isError"], true);
    let note = &result["_meta"]["loom/schema"];
    assert_eq!(note["added"], json!(["limit"]));
    assert_eq!(note["requiredAdded"], json!(["limit"]));
    assert_eq!(note["removed"], json!([]));
    assert_eq!(note["listed"], true);
    assert!(note["changedAt"].is_u64(), "{note}");
    assert_eq!(fake.count("tools/call"), 1, "the call is not sent again");
    pool.shutdown().await;
}

#[tokio::test]
async fn an_announced_change_reaches_clients_once_whether_or_not_the_list_moved() {
    let fake = Fake::new("announce");
    let pool = loom::Pool::start(&fake.config(|_| {}), &fake.dir).await;
    let mut bus = pool.subscribe();
    pool.list_all().await;

    // The server says its tools changed and they did not. The client still
    // hears it: the notification is the server's word, not loom's finding.
    pool.call("docs__announce", json!({})).await.unwrap();
    let notice = tokio::time::timeout(Duration::from_secs(5), bus.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(required_of(&notice.tools), json!(["q"]));

    // They did change: one notice, not one from the re-list and another
    // from the announcement.
    fake.schema(&["q", "limit"]);
    pool.call("docs__announce", json!({})).await.unwrap();
    let notice = tokio::time::timeout(Duration::from_secs(5), bus.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(required_of(&notice.tools), json!(["q", "limit"]));
    let extra = tokio::time::timeout(Duration::from_millis(500), bus.recv()).await;
    assert!(
        extra.is_err(),
        "a second notice for the same change: {extra:?}"
    );
    pool.shutdown().await;
}
