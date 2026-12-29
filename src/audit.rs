//! Bounded audit and trace ring buffer for proxy activity.
//!
//! Records tool calls, resource reads, prompt fetches, schema changes, and
//! server lifecycle events with sensitive argument keys redacted so the
//! window (`GET /api/traces`) and CLI (`loom logs`) can inspect live traffic
//! without leaking tokens or secrets.

use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::RwLock;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;

const DEFAULT_CAPACITY: usize = 500;
const MAX_PREVIEW_CHARS: usize = 200;

/// One recorded proxy trace event.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TraceEntry {
    pub id: u64,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
    /// `"tool_call" | "schema_change" | "resource_read" | "prompt_get" | "server_event"`
    pub kind: String,
    /// `"mcp" | "cli" | "ui" | "daemon"`
    pub source: String,
    pub server: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    pub duration_ms: u64,
    /// `"ok" | "tool_error" | "blocked" | "error"`
    pub status: String,
    pub cached: bool,
    pub retries: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// Input parameters for recording a trace entry.
#[derive(Debug, Clone)]
pub struct NewTrace {
    pub kind: String,
    pub source: String,
    pub server: String,
    pub tool: Option<String>,
    pub duration_ms: u64,
    pub status: String,
    pub cached: bool,
    pub retries: u8,
    pub args: Option<Value>,
    pub summary: Option<String>,
}

/// Bounded in-memory audit log and monotonic change sequence counter.
pub struct AuditLog {
    capacity: usize,
    entries: RwLock<VecDeque<TraceEntry>>,
    next_id: AtomicU64,
    event_seq: AtomicU64,
    total_calls: AtomicU64,
}

impl Default for AuditLog {
    fn default() -> Self {
        Self::new(DEFAULT_CAPACITY)
    }
}

impl AuditLog {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: RwLock::new(VecDeque::with_capacity(capacity.min(DEFAULT_CAPACITY))),
            next_id: AtomicU64::new(1),
            event_seq: AtomicU64::new(1),
            total_calls: AtomicU64::new(0),
        }
    }

    pub fn event_seq(&self) -> u64 {
        self.event_seq.load(Ordering::SeqCst)
    }

    pub fn bump_event(&self) -> u64 {
        self.event_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn total_calls(&self) -> u64 {
        self.total_calls.load(Ordering::Relaxed)
    }

    pub fn record(&self, input: NewTrace) -> TraceEntry {
        if input.kind == "tool_call" {
            self.total_calls.fetch_add(1, Ordering::Relaxed);
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let entry = TraceEntry {
            id,
            timestamp: unix_ms(),
            kind: input.kind,
            source: input.source,
            server: input.server,
            tool: input.tool,
            duration_ms: input.duration_ms,
            status: input.status,
            cached: input.cached,
            retries: input.retries,
            args_preview: input.args.as_ref().and_then(redact_args_preview),
            summary: input.summary.map(|s| truncate_chars(&s, MAX_PREVIEW_CHARS)),
        };
        if let Ok(mut guard) = self.entries.write() {
            if guard.len() >= self.capacity {
                guard.pop_front();
            }
            guard.push_back(entry.clone());
        }
        self.bump_event();
        entry
    }

    /// Return recent traces, newest first, optionally filtered by `server`
    /// and strictly newer than `since`.
    pub fn list(&self, server: Option<&str>, limit: usize, since: u64) -> Vec<TraceEntry> {
        let cap = limit.clamp(1, self.capacity);
        let Ok(guard) = self.entries.read() else {
            return Vec::new();
        };
        guard
            .iter()
            .rev()
            .filter(|e| e.id > since)
            .filter(|e| server.is_none_or(|s| e.server == s))
            .take(cap)
            .cloned()
            .collect()
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.entries.write() {
            guard.clear();
        }
        self.bump_event();
    }
}

/// Redact sensitive keys recursively and produce a short compact JSON preview.
pub fn redact_args_preview(value: &Value) -> Option<String> {
    if value.is_null() {
        return None;
    }
    if let Some(obj) = value.as_object() {
        if obj.is_empty() {
            return None;
        }
    }
    let redacted = redact_value(value);
    let text = serde_json::to_string(&redacted).ok()?;
    Some(truncate_chars(&text, MAX_PREVIEW_CHARS))
}

fn redact_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if is_sensitive_key(k) {
                    out.insert(k.clone(), Value::String("[REDACTED]".into()));
                } else {
                    out.insert(k.clone(), redact_value(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_value).collect()),
        other => other.clone(),
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase().replace('-', "_");
    normalized == "key"
        || normalized.contains("token")
        || normalized.contains("secret")
        || normalized.contains("password")
        || normalized.contains("passwd")
        || normalized.contains("authorization")
        || normalized.contains("api_key")
        || normalized.contains("apikey")
        || normalized.contains("access_key")
        || normalized.contains("private_key")
        || normalized.contains("credential")
        || normalized.contains("cookie")
        || normalized.contains("bearer")
        || normalized.contains("jwt")
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn sensitive_keys_are_redacted_recursively() {
        let args = json!({
            "query": "rust",
            "apiKey": "sk-1234",
            "nested": {
                "authorization": "Bearer xyz",
                "password": "hunter2",
                "token": "abc",
                "safe": 42
            }
        });
        let preview = redact_args_preview(&args).unwrap();
        assert!(preview.contains("rust"), "{preview}");
        assert!(preview.contains("42"), "{preview}");
        assert!(!preview.contains("sk-1234"), "{preview}");
        assert!(!preview.contains("Bearer xyz"), "{preview}");
        assert!(!preview.contains("hunter2"), "{preview}");
        assert!(!preview.contains("\"abc\""), "{preview}");
        assert!(preview.contains("[REDACTED]"), "{preview}");
    }

    #[test]
    fn hyphenated_and_header_secret_keys_are_redacted() {
        let args = json!({
            "x-api-key": "k-1",
            "api-key": "k-2",
            "private-key": "k-3",
            "access-key": "k-4",
            "Set-Cookie": "sid=abc",
            "bearer": "tok-5",
            "x-jwt-token": "eyJ...",
            "jwt": "eyJ2...",
            "keyboard": "mechanical"
        });
        let redacted = redact_value(&args);
        for key in [
            "x-api-key",
            "api-key",
            "private-key",
            "access-key",
            "Set-Cookie",
            "bearer",
            "x-jwt-token",
            "jwt",
        ] {
            assert_eq!(redacted[key], "[REDACTED]", "key {key} not redacted");
        }
        assert_eq!(redacted["keyboard"], "mechanical");
    }

    #[test]
    fn ring_buffer_bounds_entries_and_filters_by_server_and_since() {
        let log = AuditLog::new(3);
        for i in 0..5 {
            log.record(NewTrace {
                kind: "tool_call".into(),
                source: "cli".into(),
                server: if i % 2 == 0 { "a" } else { "b" }.into(),
                tool: Some(format!("t{i}")),
                duration_ms: 10,
                status: "ok".into(),
                cached: false,
                retries: 0,
                args: Some(json!({"i": i})),
                summary: None,
            });
        }
        assert_eq!(log.total_calls(), 5);
        let all = log.list(None, 10, 0);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].id, 5);
        assert_eq!(all[2].id, 3);

        let only_a = log.list(Some("a"), 10, 0);
        assert_eq!(only_a.len(), 2);
        assert!(only_a.iter().all(|e| e.server == "a"));

        let after_4 = log.list(None, 10, 4);
        assert_eq!(after_4.len(), 1);
        assert_eq!(after_4[0].id, 5);
    }
}
