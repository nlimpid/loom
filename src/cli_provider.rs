//! Stateless external CLI provider backend (`transport: "cli"`,
//! `loom-provider/v1`).
//!
//! Lets an arbitrary local CLI binary (such as `ops-cli` or a local workflow tool)
//! act as an MCP capability provider without implementing JSON-RPC or MCP
//! framing:
//! - Discovery runs `<command> <args...> <manifestArgs...>` and reads a `loom-provider/v1` JSON
//!   manifest from stdout.
//! - Invocation runs `<command> <args...> <callArgs...> <tool>` with `{ tool, arguments, context: {
//!   server, provider } }` on stdin, normalizing MCP `CallToolResult`, arbitrary JSON, or plain
//!   text output cleanly.

use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;

use anyhow::anyhow;
use anyhow::Context;
use anyhow::Result;
use serde_json::json;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::oneshot;

use crate::backend::ListedTools;
use crate::config::ServerConfig;
use crate::enhance::CancelledError;
use crate::protocol::Tool;

pub const PROTOCOL_V1: &str = "loom-provider/v1";

/// Parsed result of running a `loom-provider/v1` manifest command.
#[derive(Debug, Clone)]
pub struct ProviderManifest {
    pub protocol: String,
    pub name: Option<String>,
    pub version: Option<String>,
    pub tools: ListedTools,
    pub resources: Vec<Value>,
    pub resource_templates: Vec<Value>,
    pub prompts: Vec<Value>,
}

/// Run the provider's manifest command and parse its `loom-provider/v1` JSON
/// output into tools, optional resources, resource templates, and prompts.
pub async fn discover(cfg: &ServerConfig, timeout: Duration) -> Result<ProviderManifest> {
    let program = cfg
        .command
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("{}: cli provider has no command", cfg.name))?;
    let mut cmd = Command::new(program);
    cmd.args(&cfg.args)
        .args(cfg.resolved_manifest_args())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in &cfg.env {
        cmd.env(k, v);
    }
    if let Some(cwd) = &cfg.cwd {
        cmd.current_dir(cwd);
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("{}: starting cli provider {program}", cfg.name))?;
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| {
            anyhow!(
                "{}: manifest command did not answer in {}s",
                cfg.name,
                timeout.as_secs()
            )
        })?
        .with_context(|| format!("{}: waiting for manifest command", cfg.name))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        anyhow::bail!(
            "{}: manifest exited with {}{}",
            cfg.name,
            output.status,
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        );
    }
    parse_manifest(&cfg.name, &output.stdout)
}

/// Parse raw `loom-provider/v1` JSON bytes from a provider manifest.
pub fn parse_manifest(server: &str, bytes: &[u8]) -> Result<ProviderManifest> {
    let raw: Value = serde_json::from_slice(bytes)
        .with_context(|| format!("{server}: cli provider manifest is not valid JSON"))?;
    let obj = raw
        .as_object()
        .ok_or_else(|| anyhow!("{server}: cli provider manifest must be a JSON object"))?;
    let protocol = match obj.get("protocol").and_then(Value::as_str) {
        Some(p) if p == PROTOCOL_V1 => p.to_string(),
        Some(other) => {
            anyhow::bail!(
                "{server}: unsupported cli provider protocol {other:?}; expected {PROTOCOL_V1:?}"
            )
        }
        None => {
            anyhow::bail!(
                "{server}: cli provider manifest missing required \"protocol\": \"{PROTOCOL_V1}\""
            )
        }
    };

    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let tool_entries = obj
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("{server}: cli provider manifest missing \"tools\" array"))?;
    let mut tools = Vec::new();
    let mut icons = HashMap::new();
    let mut skipped = 0usize;
    for entry in tool_entries {
        match serde_json::from_value::<Tool>(entry.clone()) {
            Ok(tool) if !tool.name.is_empty() => {
                if let Some(ic) = entry.get("icons").filter(|v| v.is_array()) {
                    icons.insert(tool.name.clone(), ic.clone());
                }
                tools.push(tool);
            }
            _ => {
                skipped += 1;
                tracing::warn!(server = %server, "skipping cli provider tool with no name: {entry}");
            }
        }
    }
    if tools.is_empty() && skipped > 0 {
        anyhow::bail!("{server}: cli provider manifest had {skipped} tool(s) and none had a name");
    }

    let resources = obj
        .get("resources")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let resource_templates = obj
        .get("resourceTemplates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let prompts = obj
        .get("prompts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    Ok(ProviderManifest {
        protocol,
        name,
        version,
        tools: ListedTools::from_tools_with_icons(tools, icons),
        resources,
        resource_templates,
        prompts,
    })
}

/// Invoke one tool on a `loom-provider/v1` CLI provider, passing structured
/// JSON on stdin and normalizing stdout/stderr into an MCP `CallToolResult`.
pub async fn call_tool(
    cfg: &ServerConfig,
    exposed_server: &str,
    tool_name: &str,
    arguments: Value,
    timeout: Duration,
    cancel_rx: Option<oneshot::Receiver<()>>,
) -> Result<Value> {
    let program = cfg
        .command
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("{}: cli provider has no command", cfg.name))?;
    let mut cmd = Command::new(program);
    cmd.args(&cfg.args)
        .args(cfg.resolved_call_args())
        .arg(tool_name)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in &cfg.env {
        cmd.env(k, v);
    }
    if let Some(cwd) = &cfg.cwd {
        cmd.current_dir(cwd);
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("{}: starting cli provider {program}", cfg.name))?;

    let payload = json!({
        "tool": tool_name,
        "arguments": arguments,
        "context": {
            "server": exposed_server,
            "provider": cfg.name,
        }
    });
    let mut stdin_bytes = serde_json::to_vec(&payload)?;
    stdin_bytes.push(b'\n');
    let stdin = child.stdin.take();
    let run = async move {
        let write_fut = async move {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(&stdin_bytes).await;
                let _ = stdin.shutdown().await;
            }
        };
        let (_, output) = tokio::join!(write_fut, child.wait_with_output());
        output
    };

    let waited = if let Some(cancel) = cancel_rx {
        tokio::select! {
            res = tokio::time::timeout(timeout, run) => Some(res),
            _ = cancel => None,
        }
    } else {
        Some(tokio::time::timeout(timeout, run).await)
    };

    let output = match waited {
        None => {
            return Err(CancelledError {
                server: cfg.name.clone(),
                operation: tool_name.to_string(),
            }
            .into())
        }
        Some(Err(_)) => {
            anyhow::bail!(
                "{}: {tool_name} did not answer in {}s",
                cfg.name,
                timeout.as_secs()
            )
        }
        Some(Ok(res)) => res.with_context(|| format!("{}: waiting for {tool_name}", cfg.name))?,
    };

    Ok(normalize_cli_output(
        &output.stdout,
        &output.stderr,
        output.status.success(),
    ))
}

/// Convert raw CLI provider stdout/stderr + exit status into an MCP
/// `CallToolResult`:
/// - JSON object with `"content"` array -> used directly (forcing `isError: true` and stripping
///   `structuredContent` on non-zero exit)
/// - Any other valid JSON value -> wrapped with `content` text mirror (+ `structuredContent` only
///   when `exit_ok` is `true`, honoring the MCP `2026-07-28` `isError: true` exemption)
/// - Plain text -> wrapped in a single text content item (falling back to stderr on failure).
pub fn normalize_cli_output(stdout: &[u8], stderr: &[u8], exit_ok: bool) -> Value {
    let out_text = String::from_utf8_lossy(stdout).trim().to_string();
    let err_text = String::from_utf8_lossy(stderr).trim().to_string();

    if !out_text.is_empty() {
        if let Ok(val) = serde_json::from_str::<Value>(&out_text) {
            if let Value::Object(mut map) = val {
                if map.get("content").is_some_and(Value::is_array) {
                    if !exit_ok {
                        map.insert("isError".into(), Value::Bool(true));
                        map.remove("structuredContent");
                    } else {
                        map.entry("isError").or_insert(Value::Bool(false));
                    }
                    return Value::Object(map);
                }
                let obj_val = Value::Object(map);
                let text = serde_json::to_string(&obj_val).unwrap_or(out_text);
                if !exit_ok {
                    return json!({
                        "content": [{"type": "text", "text": text}],
                        "isError": true,
                    });
                }
                return json!({
                    "content": [{"type": "text", "text": text}],
                    "structuredContent": obj_val,
                    "isError": false,
                });
            }
            let text = serde_json::to_string(&val).unwrap_or(out_text);
            if !exit_ok {
                return json!({
                    "content": [{"type": "text", "text": text}],
                    "isError": true,
                });
            }
            return json!({
                "content": [{"type": "text", "text": text}],
                "structuredContent": val,
                "isError": false,
            });
        }
    }

    let text = if exit_ok {
        out_text
    } else if !err_text.is_empty() && !out_text.is_empty() {
        format!("{out_text}\n{err_text}")
    } else if !err_text.is_empty() {
        err_text
    } else if !out_text.is_empty() {
        out_text
    } else {
        "command exited with non-zero status".to_string()
    };
    json!({
        "content": [{"type": "text", "text": text}],
        "isError": !exit_ok,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Transport;

    #[test]
    fn parse_manifest_rejects_missing_or_wrong_protocol() {
        let missing = parse_manifest("opscli", br#"{"tools": []}"#).unwrap_err();
        assert!(
            missing.to_string().contains("loom-provider/v1"),
            "{missing}"
        );
        let wrong = parse_manifest("opscli", br#"{"protocol": "v0", "tools": []}"#).unwrap_err();
        assert!(wrong.to_string().contains("unsupported"), "{wrong}");

        let ok = parse_manifest(
            "opscli",
            br#"{
                "protocol": "loom-provider/v1",
                "name": "opscli",
                "version": "1.2.0",
                "tools": [{"name": "submit_approval", "description": "Submit SQL approval"}]
            }"#,
        )
        .unwrap();
        assert_eq!(ok.protocol, PROTOCOL_V1);
        assert_eq!(ok.name.as_deref(), Some("opscli"));
        assert_eq!(ok.tools.tools.len(), 1);
        assert_eq!(ok.tools.tools[0].name, "submit_approval");
    }

    #[test]
    fn normalize_cli_output_handles_mcp_json_plain_json_and_text_errors() {
        // 1. Direct MCP CallToolResult passthrough, flipping isError on non-zero exit.
        let mcp = normalize_cli_output(
            br#"{"content":[{"type":"text","text":"already mcp"}]}"#,
            b"",
            true,
        );
        assert_eq!(mcp["content"][0]["text"], "already mcp");
        assert_eq!(mcp["isError"], false);

        let mcp_fail = normalize_cli_output(
            br#"{"content":[{"type":"text","text":"partial"}],"isError":false}"#,
            b"",
            false,
        );
        assert_eq!(mcp_fail["isError"], true);

        // 2. Arbitrary JSON wraps with structuredContent + text mirror.
        let plain_json = normalize_cli_output(br#"{"id":42,"ok":true}"#, b"", true);
        assert_eq!(
            plain_json["structuredContent"],
            json!({"id": 42, "ok": true})
        );
        assert_eq!(plain_json["isError"], false);
        assert!(plain_json["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("42"));

        // 3. Plain text and stderr on failure.
        let text_ok = normalize_cli_output(b"done\n", b"", true);
        assert_eq!(text_ok["content"][0]["text"], "done");
        assert_eq!(text_ok["isError"], false);

        let text_err = normalize_cli_output(b"", b"permission denied\n", false);
        assert_eq!(text_err["content"][0]["text"], "permission denied");
        assert_eq!(text_err["isError"], true);

        // 4. Non-zero exit on arbitrary JSON must NOT attach structuredContent alongside isError.
        let json_err = normalize_cli_output(br#"{"error":"boom","code":500}"#, b"", false);
        assert_eq!(json_err["isError"], true);
        assert!(json_err.get("structuredContent").is_none());
        assert!(json_err["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("boom"));

        let arr_err = normalize_cli_output(br#"["err1","err2"]"#, b"", false);
        assert_eq!(arr_err["isError"], true);
        assert!(arr_err.get("structuredContent").is_none());
    }

    #[tokio::test]
    async fn call_tool_cancels_even_with_large_stdin_and_hung_child() {
        let cfg = ServerConfig {
            name: "hung-cli".into(),
            enabled: true,
            transport: Transport::Cli,
            command: Some("/bin/sh".into()),
            args: vec!["-c".into(), "sleep 30".into()],
            manifest_args: Vec::new(),
            call_args: Vec::new(),
            env: Default::default(),
            cwd: None,
            url: None,
            headers: Default::default(),
            about: None,
            merge_into: None,
            merge_override: false,
        };
        // Payload larger than typical OS pipe buffer (256 KiB) to ensure stdin
        // write runs inside timeout + cancel_rx select!.
        let big = "x".repeat(256 * 1024);
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = tx.send(());
        });
        let err = call_tool(
            &cfg,
            "hung-cli",
            "slow",
            json!({"blob": big}),
            Duration::from_secs(10),
            Some(rx),
        )
        .await
        .unwrap_err();
        assert!(
            err.downcast_ref::<CancelledError>().is_some(),
            "expected CancelledError, got: {err}"
        );
    }
}
