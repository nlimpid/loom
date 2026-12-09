//! JSON-RPC 2.0 and the slice of MCP this daemon speaks.
//!
//! Tools only. Resources and prompts are left to the backend; loom answers
//! `resources/list` and `prompts/list` empty so a client that asks anyway
//! does not treat the server as broken.

use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use serde_json::Value;

pub const JSONRPC: &str = "2.0";
pub const PROTOCOL_VERSION: &str = "2025-06-18";
pub const SUPPORTED_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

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

/// Initialize result. `listChanged` is always advertised: a backend can
/// change its schema after the client has listed, and loom forwards that.
pub fn initialize_result(
    name: &str,
    version: &str,
    instructions: &str,
    client_version: &str,
) -> Value {
    let negotiated = if SUPPORTED_VERSIONS.contains(&client_version) {
        client_version
    } else {
        PROTOCOL_VERSION
    };
    json!({
        "protocolVersion": negotiated,
        "capabilities": {
            "tools": {"listChanged": true},
            "resources": {},
            "prompts": {}
        },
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
}
