//! JSON-RPC 2.0 and the MCP protocol surface this daemon speaks.
//!
//! Supports dual-era Streamable HTTP negotiation (`2026-07-28`, `2025-11-25`,
//! `2025-06-18`, `2025-03-26`, `2024-11-05`), tools, resources, prompts,
//! completions, and proxy-synthesized async tasks.

use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use serde_json::Value;

pub const JSONRPC: &str = "2.0";
pub const PROTOCOL_VERSION: &str = "2025-11-25";
pub const SUPPORTED_VERSIONS: &[&str] = &[
    "2026-07-28",
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];

/// Negotiate the protocol version to speak with a client. Echoes any
/// supported version requested, otherwise defaults to [`PROTOCOL_VERSION`].
pub fn negotiate_version(requested: Option<&str>) -> &'static str {
    if let Some(req) = requested {
        for &v in SUPPORTED_VERSIONS {
            if v == req {
                return v;
            }
        }
    }
    PROTOCOL_VERSION
}

/// Whether `version` supports `outputSchema` and `structuredContent`
/// (introduced in `2025-06-18`).
pub fn supports_structured_output(version: &str) -> bool {
    version >= "2025-06-18"
}

/// Whether `version` uses the `2026-07-28` stateless core semantics
/// (`server/discover`, cacheable catalog metadata, header routing).
pub fn is_stateless_era(version: &str) -> bool {
    version >= "2026-07-28"
}

/// A JSON-RPC message as it arrives: a request (has `id`), a notification
/// (method, no id), or a response (no method).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    #[serde(default = "jsonrpc_version")]
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

fn jsonrpc_version() -> String {
    JSONRPC.to_string()
}

impl Message {
    pub fn is_response(&self) -> bool {
        self.method.is_none() && (self.result.is_some() || self.error.is_some())
    }

    pub fn is_notification(&self) -> bool {
        self.method.is_some() && self.id.is_none()
    }

    pub fn request(id: Value, method: &str, params: Option<Value>) -> Self {
        Self {
            jsonrpc: JSONRPC.to_string(),
            id: Some(id),
            method: Some(method.to_string()),
            params,
            result: None,
            error: None,
        }
    }

    pub fn notification(method: &str, params: Option<Value>) -> Self {
        Self {
            jsonrpc: JSONRPC.to_string(),
            id: None,
            method: Some(method.to_string()),
            params,
            result: None,
            error: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

/// So a backend's JSON-RPC error survives `anyhow` and the pool can read
/// its code back with `downcast_ref`.
impl std::error::Error for RpcError {}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn parse() -> Self {
        Self::new(-32700, "parse error")
    }
    pub fn invalid_request() -> Self {
        Self::new(-32600, "invalid request")
    }
    pub fn method_not_found(method: &str) -> Self {
        Self::new(-32601, format!("method not found: {method}"))
    }
    pub fn invalid_params(why: impl Into<String>) -> Self {
        Self::new(-32602, format!("invalid params: {}", why.into()))
    }
    pub fn internal(why: impl Into<String>) -> Self {
        Self::new(-32603, why.into())
    }
}

pub fn ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc": JSONRPC, "id": id, "result": result})
}

pub fn err(id: Value, error: RpcError) -> Value {
    json!({"jsonrpc": JSONRPC, "id": id, "error": error})
}

/// One tool as a backend listed it. Extra fields (`title`, `annotations`,
/// `outputSchema`, `_meta`) are kept so a schema change is the backend's
/// change, not loom's rewriting of it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Tool {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(
        rename = "inputSchema",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub input_schema: Option<Value>,
    #[serde(
        rename = "outputSchema",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub output_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Value>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

impl Tool {
    /// The identity a client uses to decide whether its cached schema is
    /// still the one the server will accept: SHA-256, in hex, of the name,
    /// description, input schema and output schema. serde_json is built
    /// without `preserve_order`, so objects serialize with sorted keys and
    /// two schemas that differ only in key order share a key.
    pub fn key(&self) -> String {
        use sha2::Digest;
        use sha2::Sha256;
        let canonical = json!([
            self.name,
            self.description,
            self.input_schema,
            self.output_schema,
        ]);
        hex(&Sha256::digest(canonical.to_string().as_bytes()))
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `tools/list` result, one page.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ToolList {
    #[serde(default)]
    pub tools: Vec<Tool>,
    #[serde(
        rename = "nextCursor",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub next_cursor: Option<String>,
}

pub fn tool_result_text(text: &str, is_error: bool) -> Value {
    json!({
        "content": [{"type": "text", "text": text}],
        "isError": is_error
    })
}

/// Capabilities object shared by `initialize` and `2026-07-28` `server/discover`.
pub fn server_capabilities() -> Value {
    json!({
        "tools": {"listChanged": true},
        "resources": {},
        "prompts": {},
        "completions": {},
        "tasks": {
            "list": {},
            "cancel": {},
            "requests": {
                "tools": {
                    "call": {}
                }
            }
        }
    })
}

/// Initialize result. `listChanged` is always advertised: a backend can
/// change its schema after the client has listed, and loom forwards that.
pub fn initialize_result(
    name: &str,
    version: &str,
    instructions: &str,
    client_version: &str,
) -> Value {
    let negotiated = negotiate_version(Some(client_version));
    json!({
        "protocolVersion": negotiated,
        "capabilities": server_capabilities(),
        "serverInfo": {"name": name, "version": version},
        "instructions": instructions
    })
}

/// `2026-07-28` stateless `server/discover` result.
pub fn discover_result(
    name: &str,
    version: &str,
    instructions: &str,
    requested_version: Option<&str>,
) -> Value {
    let negotiated = negotiate_version(requested_version.or(Some("2026-07-28")));
    json!({
        "protocolVersion": negotiated,
        "supportedVersions": SUPPORTED_VERSIONS,
        "capabilities": server_capabilities(),
        "serverInfo": {"name": name, "version": version},
        "instructions": instructions
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_changes_when_schema_changes() {
        let a = Tool {
            name: "search".into(),
            title: None,
            description: Some("find things".into()),
            input_schema: Some(json!({"type": "object", "properties": {"q": {"type": "string"}}})),
            output_schema: None,
            annotations: None,
            meta: None,
        };
        let mut b = a.clone();
        b.input_schema = Some(
            json!({"type": "object", "properties": {"q": {"type": "string"}, "limit": {"type": "integer"}}}),
        );
        assert_ne!(a.key(), b.key());
        assert_eq!(a.key(), a.clone().key());
    }

    #[test]
    fn two_schemas_that_differ_only_in_key_order_share_a_key() {
        let a: Tool = serde_json::from_str(
            r#"{"name":"search","inputSchema":{"type":"object","properties":{"q":{"type":"string"},"limit":{"type":"integer"}}}}"#,
        )
        .unwrap();
        let b: Tool = serde_json::from_str(
            r#"{"inputSchema":{"properties":{"limit":{"type":"integer"},"q":{"type":"string"}},"type":"object"},"name":"search"}"#,
        )
        .unwrap();
        assert_eq!(a.key(), b.key());
    }

    #[test]
    fn notification_has_no_id() {
        let n = Message::notification("notifications/tools/list_changed", None);
        let v = serde_json::to_value(&n).unwrap();
        assert!(v.get("id").is_none());
        assert_eq!(v["method"], "notifications/tools/list_changed");
    }

    #[test]
    fn version_negotiation_and_structured_output_gates() {
        assert_eq!(negotiate_version(Some("2026-07-28")), "2026-07-28");
        assert_eq!(negotiate_version(Some("2024-11-05")), "2024-11-05");
        assert_eq!(negotiate_version(Some("2099-01-01")), PROTOCOL_VERSION);
        assert!(supports_structured_output("2025-06-18"));
        assert!(supports_structured_output("2026-07-28"));
        assert!(!supports_structured_output("2025-03-26"));
        assert!(!supports_structured_output("2024-11-05"));
        assert!(is_stateless_era("2026-07-28"));
        assert!(!is_stateless_era("2025-11-25"));
    }
}
