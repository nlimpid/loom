//! `POST /api/call`: one CLI call, one request, one server.
//!
//! `/mcp`'s `tools/call` takes JSON arguments. Turning `--title bug` into
//! arguments needs the tool's schema, and a CLI holding only `/mcp` would
//! have to list every server first. This route takes the words as typed
//! and binds them in the daemon, against the named server's schema, so
//! the CLI makes one request and only that server is started or listed.
//!
//! ```text
//! POST /api/call  {"server": "github", "tool": "create-issue",
//!                  "argv": ["--title", "bug"], "json": {...}?}
//! 200 {"result": <tools/call result>, "output": "json"?}
//! 200 {"help": "…"}
//! 401 {"error": "…"}                    no or wrong token (server.rs checks it)
//! 404 {"error": "…", "serving": [...]}  unknown server or tool
//! 422 {"error": "…", "kind": "unknown_flag" | "missing" | "bad_value" | "ambiguous",
//!      "flag": "limt", "suggest": "limit", "removed": false}
//! 502 {"error": "…"}                    the backend could not be reached
//! ```
//!
//! Accept on cache, refuse on fresh: a call binds against the cached list,
//! and a refusal is made only after listing that server again. A list
//! that fails is a 502, never a call made without a schema. A tool call
//! is never resent.

use serde::Deserialize;
use serde_json::{json, Value};

use crate::commands::{self, Bound, FlagError, Match};
use crate::pool::{ExposedTool, Pool};

#[derive(Debug, Deserialize)]
struct CallBody {
    server: String,
    tool: String,
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    json: Option<Value>,
}

/// Run one call. Returns the HTTP status and the JSON body.
pub async fn call(pool: &Pool, body: &[u8]) -> (u16, Value) {
    let body: CallBody = match serde_json::from_slice(body) {
        Ok(b) => b,
        Err(e) => return (400, json!({"error": format!("invalid call: {e}")})),
    };
    let servers: Vec<String> = pool
        .server_abouts()
        .await
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    let server = match commands::match_name(&body.server, servers.iter().map(String::as_str)) {
        Match::Found(s) => s.to_string(),
        Match::Ambiguous(both) => {
            return (
                422,
                json!({"error": format!("{} could be {}", body.server, both.join(" or ")), "kind": "ambiguous"}),
            )
        }
        Match::None => {
            return (
                404,
                json!({"error": format!("no server {}", body.server), "serving": servers}),
            )
        }
    };
    let mut relisted = false;
    loop {
        let tools = match pool.server_tools(&server, relisted).await {
            Ok(t) => t,
            Err(e) => {
                return (
                    502,
                    json!({"error": format!("{server}: tools/list failed: {e}")}),
                )
            }
        };
        // Read after the list, so a re-list that found the change has
        // already kept the list before it.
        let previous = pool.previous(&server).await;
        let refusal = match find(&server, &tools, &body.tool) {
            Ok(tool) => {
                let before = previous.as_ref().and_then(|(old, at)| {
                    Some((old.tools.iter().find(|t| t.name == tool.tool)?, *at))
                });
                match commands::bind(tool, &body.argv, body.json.as_ref(), before) {
                    Ok(Bound::Help(text)) => return (200, json!({"help": text})),
                    Ok(Bound::Call { arguments, output }) => {
                        return match pool.call_on(&server, &tool.tool, arguments).await {
                            Ok(result) => {
                                let mut out = json!({"result": result});
                                if let Some(o) = output {
                                    out["output"] = json!(o);
                                }
                                (200, out)
                            }
                            Err(e) => (502, json!({"error": e.to_string()})),
                        };
                    }
                    Err(e) => flag_refusal(&e),
                }
            }
            Err(refusal) => refusal,
        };
        if relisted {
            return refusal;
        }
        relisted = true;
    }
}

fn find<'a>(
    server: &str,
    tools: &'a [ExposedTool],
    typed: &str,
) -> Result<&'a ExposedTool, (u16, Value)> {
    match commands::match_name(typed, tools.iter().map(|t| t.tool.as_str())) {
        Match::Found(name) => Ok(tools.iter().find(|t| t.tool == name).unwrap()),
        Match::Ambiguous(both) => Err((
            422,
            json!({"error": format!("{typed} could be {}", both.join(" or ")), "kind": "ambiguous"}),
        )),
        Match::None => {
            let serving: Vec<String> = tools
                .iter()
                .map(|t| format!("{} {}", t.server, t.tool))
                .collect();
            Err((
                404,
                json!({"error": format!("{server} has no tool {typed}"), "serving": serving}),
            ))
        }
    }
}

fn flag_refusal(e: &FlagError) -> (u16, Value) {
    (
        422,
        json!({
            "error": e.message,
            "kind": e.kind.as_str(),
            "flag": e.flag,
            "suggest": e.suggest,
            "removed": e.removed,
        }),
    )
}
