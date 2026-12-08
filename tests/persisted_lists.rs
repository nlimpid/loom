//! A restarted daemon answers `tools/list` from the list it saved, without
//! starting the server. The first call lists again, and when the server
//! changed while the daemon was down, the clients are told.

use std::time::Duration;

use serde_json::json;

#[tokio::test]
async fn a_restarted_daemon_lists_from_disk_and_the_first_call_lists_again() {
    let dir = std::env::temp_dir().join(format!("loom-persist-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let starts = dir.join("starts.log");
    let grown = dir.join("grown");

    // Each start appends a line, so the test can count them. The schema
    // gains `limit` once the `grown` file exists.
    let fake = dir.join("fake.py");
    std::fs::write(
        &fake,
        format!(
            r#"
import json, os, sys
open({starts:?}, "a").write("start\n")
def reply(i, result):
    sys.stdout.write(json.dumps({{"jsonrpc": "2.0", "id": i, "result": result}}) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if "id" not in msg:
        continue
    method = msg.get("method")
    if method == "initialize":
        reply(msg["id"], {{"protocolVersion": "2025-06-18", "capabilities": {{"tools": {{}}}}, "serverInfo": {{"name": "fake", "version": "1"}}}})
    elif method == "tools/list":
        props = {{"q": {{"type": "string"}}}}
        if os.path.exists({grown:?}):
            props["limit"] = {{"type": "integer"}}
        reply(msg["id"], {{"tools": [{{"name": "search", "inputSchema": {{"type": "object", "properties": props}}}}]}})
    elif method == "tools/call":
        reply(msg["id"], {{"content": [{{"type": "text", "text": "ok"}}], "isError": False}})
    else:
        reply(msg["id"], {{}})
"#,
            starts = starts.display().to_string(),
            grown = grown.display().to_string(),
        ),
    )
    .unwrap();
    let count = || {
        std::fs::read_to_string(&starts)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };
    let has_limit = |tools: &[loom::ExposedTool]| {
        tools[0].spec.input_schema.as_ref().unwrap()["properties"]
            .get("limit")
            .is_some()
    };

    let cfg = loom::test_config(&fake);
    let first = loom::Pool::start(&cfg, &dir).await;
    let listed = first.list_all().await;
    assert_eq!(listed.len(), 1);
    assert_eq!(count(), 1);
    assert!(
        dir.join("schemas").join("docs.json").exists(),
        "the list is saved"
    );
    first.shutdown().await;

    // The server changes while no daemon is running.
    std::fs::write(&grown, "").unwrap();

    let second = loom::Pool::start(&cfg, &dir).await;
    let mut bus = second.subscribe();
    let restored = second.list_all().await;
    assert_eq!(restored.len(), 1, "tools/list answers from the saved list");
    assert!(
        !has_limit(&restored),
        "the saved list is the one from before"
    );
    assert_eq!(count(), 1, "a list after a restart starts nothing");

    let out = second
        .call("docs__search", json!({"q": "x"}))
        .await
        .expect("call");
    assert_eq!(out["content"][0]["text"], "ok");
    assert_eq!(count(), 2, "the call starts the server once");

    let notice = tokio::time::timeout(Duration::from_secs(5), bus.recv())
        .await
        .expect("notice in time")
        .expect("notice");
    assert_eq!(notice.server, "docs");
    assert!(
        has_limit(&notice.tools),
        "the notice carries the schema the server lists now"
    );
    assert!(
        has_limit(&second.list_all().await),
        "the next list is the new one"
    );
    second.shutdown().await;

    // The list before the change survives a restart too.
    let again = loom::Pool::start(&cfg, &dir).await;
    let (previous, _) = again
        .previous("docs")
        .await
        .expect("previous after a restart");
    assert!(
        previous.tools[0].input_schema.as_ref().unwrap()["properties"]
            .get("limit")
            .is_none()
    );
    assert_eq!(count(), 2, "reading it starts nothing");
    again.shutdown().await;

    // A different command under the same name does not get the old list.
    let mut moved = cfg.clone();
    moved.servers[0].args.push("--other".into());
    let third = loom::Pool::start(&moved, &dir).await;
    let _ = third.list_all().await;
    assert_eq!(count(), 3, "a list saved for another command is not used");

    third.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// The saved list goes when the server does, or when its name now points
/// at another command. A disabled server keeps it for when it comes back.
#[tokio::test]
async fn a_saved_list_is_deleted_with_its_server_and_kept_while_disabled() {
    let dir = std::env::temp_dir().join(format!("loom-persist-clean-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("fake.py");
    std::fs::write(
        &fake,
        r#"
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg:
        continue
    result = {}
    if msg.get("method") == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}
    elif msg.get("method") == "tools/list":
        result = {"tools": [{"name": "search", "inputSchema": {"type": "object"}}]}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();
    let saved = dir.join("schemas").join("docs.json");
    let cfg = loom::test_config(&fake);
    let with = |f: &dyn Fn(&mut loom::config::Config)| {
        let mut c = cfg.clone();
        f(&mut c);
        c
    };

    let pool = loom::Pool::start(&cfg, &dir).await;
    assert_eq!(pool.list_all().await.len(), 1);
    assert!(saved.exists());

    pool.apply_config(&with(&|c| c.servers[0].enabled = false))
        .await;
    assert!(saved.exists(), "a disabled server keeps its list");
    pool.apply_config(&cfg).await;
    assert!(saved.exists());

    pool.apply_config(&with(&|c| c.servers[0].args.push("--other".into())))
        .await;
    assert!(
        !saved.exists(),
        "a name that points at another command loses the old list"
    );
    assert_eq!(pool.list_all().await.len(), 1);
    assert!(saved.exists());

    pool.apply_config(&with(&|c| c.servers.clear())).await;
    assert!(!saved.exists(), "a removed server's list is deleted");
    pool.shutdown().await;

    // On start, lists of servers the config no longer names are swept;
    // a disabled server's list is not.
    let pool = loom::Pool::start(&cfg, &dir).await;
    assert_eq!(pool.list_all().await.len(), 1);
    pool.shutdown().await;
    let stray = dir.join("schemas").join("gone.json");
    std::fs::copy(&saved, &stray).unwrap();
    let pool = loom::Pool::start(&with(&|c| c.servers[0].enabled = false), &dir).await;
    assert!(
        !stray.exists(),
        "a list for a server not in the config is swept on start"
    );
    assert!(
        saved.exists(),
        "a disabled server's list survives the sweep"
    );
    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
