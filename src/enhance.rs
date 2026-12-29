//! Composable MCP Enhancement Pipeline.
//!
//! Upgrades legacy or minimal MCP backends without ever mutating an upstream
//! tool's `inputSchema`:
//! - Per-tool enable/disable filtering, aliasing, title/description/icons and `ToolAnnotations`
//!   overlays;
//! - Destructive / explicit-confirmation safety guards;
//! - Per-server concurrency caps and sliding-window RPM rate limits;
//! - Read-only response TTL cache (auto-invalidated on schema changes);
//! - Safe idempotent retries on transient transport/5xx failures;
//! - Dual-channel `structuredContent` / `outputSchema` normalization & legacy protocol version
//!   adaptation.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use serde::Serialize;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;

use crate::backend::HttpRefusal;
use crate::commands;
use crate::config::CatalogMode;
use crate::config::ServerConfig;
use crate::config::ServerEnhanceConfig;
use crate::config::ToolPolicy;
use crate::config::Transport;
use crate::names;
use crate::pool::ExposedTool;
use crate::protocol::RpcError;
use crate::protocol::Tool;
use crate::protocol::{self};

const MAX_CACHE_ENTRIES: usize = 512;

/// Effective MCP `ToolAnnotations` after merging backend values and loom
/// policy overrides.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveAnnotations {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

/// Refusal emitted when a safety guard blocks a tool call awaiting confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardError {
    pub server: String,
    pub tool: String,
    pub reason: String,
}

impl std::fmt::Display for GuardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}: {}", self.server, self.tool, self.reason)
    }
}

impl std::error::Error for GuardError {}

/// Error emitted when an in-flight tool call is cancelled by the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelledError {
    pub server: String,
    pub operation: String,
}

impl std::fmt::Display for CancelledError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {} cancelled", self.server, self.operation)
    }
}

impl std::error::Error for CancelledError {}

/// Find a configured [`ToolPolicy`] for `backend_tool` (exact match first,
/// then kebab-folded).
pub fn find_tool_policy<'a>(
    cfg: &'a ServerEnhanceConfig,
    backend_tool: &str,
) -> Option<&'a ToolPolicy> {
    if let Some(exact) = cfg.tools.get(backend_tool) {
        return Some(exact);
    }
    let folded = commands::kebab(backend_tool);
    cfg.tools
        .iter()
        .find(|(k, _)| commands::kebab(k) == folded)
        .map(|(_, v)| v)
}

/// Case-insensitive `*` glob matching supporting any number of wildcards.
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.trim().to_ascii_lowercase().chars().collect();
    let t: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Evaluate `include_tools` and `exclude_tools` glob patterns against both
/// `backend_name` and optional `alias`.
pub fn matches_tool_filters(
    cfg: &ServerEnhanceConfig,
    backend_name: &str,
    alias: Option<&str>,
) -> bool {
    let matches_any = |patterns: &[String]| -> bool {
        patterns.iter().filter(|p| !p.trim().is_empty()).any(|pat| {
            glob_matches(pat, backend_name) || alias.is_some_and(|a| glob_matches(pat, a))
        })
    };
    let has_includes = cfg.include_tools.iter().any(|p| !p.trim().is_empty());
    if has_includes && !matches_any(&cfg.include_tools) {
        return false;
    }
    if matches_any(&cfg.exclude_tools) {
        return false;
    }
    true
}

/// Whether `backend_tool` is enabled after applying both per-tool `enabled`
/// overrides and server-level `includeTools`/`excludeTools` globs.
pub fn is_tool_enabled(cfg: &ServerEnhanceConfig, backend_tool: &str) -> bool {
    let policy = find_tool_policy(cfg, backend_tool);
    if policy.and_then(|p| p.enabled) == Some(false) {
        return false;
    }
    let alias = policy
        .and_then(|p| p.alias.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    matches_tool_filters(cfg, backend_tool, alias)
}

/// Apply `default_args` (fills missing keys) and `fixed_args` (always overrides
/// keys) from `policy` onto `arguments`. Upstream `inputSchema` is never
/// mutated.
pub fn apply_tool_args(arguments: Value, policy: Option<&ToolPolicy>) -> Value {
    let Some(policy) = policy else {
        return arguments;
    };
    if policy.default_args.is_empty() && policy.fixed_args.is_empty() {
        return arguments;
    }
    let mut map = match arguments {
        Value::Object(obj) => obj,
        Value::Null => Map::new(),
        other => return other,
    };
    for (k, v) in &policy.default_args {
        map.entry(k.clone()).or_insert_with(|| v.clone());
    }
    for (k, v) in &policy.fixed_args {
        map.insert(k.clone(), v.clone());
    }
    Value::Object(map)
}

/// Resolve the effective `ToolAnnotations` from backend metadata plus policy
/// overrides.
pub fn effective_annotations(
    tool: Option<&Tool>,
    policy: Option<&ToolPolicy>,
) -> EffectiveAnnotations {
    let raw = tool
        .and_then(|t| t.annotations.as_ref())
        .and_then(Value::as_object);
    let mut eff = EffectiveAnnotations {
        title: raw
            .and_then(|o| o.get("title"))
            .and_then(Value::as_str)
            .map(str::to_string),
        read_only_hint: raw
            .and_then(|o| o.get("readOnlyHint"))
            .and_then(Value::as_bool),
        destructive_hint: raw
            .and_then(|o| o.get("destructiveHint"))
            .and_then(Value::as_bool),
        idempotent_hint: raw
            .and_then(|o| o.get("idempotentHint"))
            .and_then(Value::as_bool),
        open_world_hint: raw
            .and_then(|o| o.get("openWorldHint"))
            .and_then(Value::as_bool),
    };
    if let Some(ov) = policy.and_then(|p| p.annotations.as_ref()) {
        if let Some(t) = &ov.title {
            eff.title = Some(t.clone());
        }
        if let Some(v) = ov.read_only_hint {
            eff.read_only_hint = Some(v);
        }
        if let Some(v) = ov.destructive_hint {
            eff.destructive_hint = Some(v);
        }
        if let Some(v) = ov.idempotent_hint {
            eff.idempotent_hint = Some(v);
        }
        if let Some(v) = ov.open_world_hint {
            eff.open_world_hint = Some(v);
        }
    }
    eff
}

/// Apply non-schema metadata overlays (`alias`, `title`, `description`,
/// `annotations`) onto a backend tool. `inputSchema` is copied verbatim and
/// never modified.
pub fn apply_tool_overlay(server: &str, tool: &Tool, policy: Option<&ToolPolicy>) -> ExposedTool {
    apply_tool_overlay_from(server, server, tool, policy)
}

/// Same as [`apply_tool_overlay`], recording `origin_source` as the underlying
/// backend server that supplies `tool` (differs from `server` for `mergeInto`
/// providers).
pub fn apply_tool_overlay_from(
    server: &str,
    origin_source: &str,
    tool: &Tool,
    policy: Option<&ToolPolicy>,
) -> ExposedTool {
    let exposed_name = policy
        .and_then(|p| p.alias.as_deref())
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .unwrap_or(&tool.name);
    let mut spec = tool.clone();
    if let Some(policy) = policy {
        if let Some(title) = policy.title.as_deref().filter(|s| !s.is_empty()) {
            spec.title = Some(title.to_string());
        }
        if let Some(desc) = policy.description.as_deref().filter(|s| !s.is_empty()) {
            spec.description = Some(desc.to_string());
        }
        if let Some(ov) = policy.annotations.as_ref().filter(|a| !a.is_empty()) {
            let mut map = spec
                .annotations
                .take()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            if let Some(t) = &ov.title {
                map.insert("title".into(), Value::String(t.clone()));
            }
            if let Some(v) = ov.read_only_hint {
                map.insert("readOnlyHint".into(), Value::Bool(v));
            }
            if let Some(v) = ov.destructive_hint {
                map.insert("destructiveHint".into(), Value::Bool(v));
            }
            if let Some(v) = ov.idempotent_hint {
                map.insert("idempotentHint".into(), Value::Bool(v));
            }
            if let Some(v) = ov.open_world_hint {
                map.insert("openWorldHint".into(), Value::Bool(v));
            }
            spec.annotations = Some(Value::Object(map));
        }
    }
    ExposedTool {
        router_name: names::router_name(server, exposed_name),
        server: server.to_string(),
        tool: tool.name.clone(),
        origin_source: origin_source.to_string(),
        spec,
    }
}

/// Serialize an exposed tool for MCP `tools/list`, attaching `icons` overlays
/// (or upstream `icons`) and adapting `outputSchema` for older clients.
pub fn tool_to_json_for_version(
    exposed: &ExposedTool,
    policy: Option<&ToolPolicy>,
    upstream_icons: Option<&Value>,
    protocol_version: &str,
) -> Value {
    let mut spec = serde_json::to_value(&exposed.spec).unwrap_or_else(|_| json!({}));
    if let Some(obj) = spec.as_object_mut() {
        obj.insert("name".into(), Value::String(exposed.router_name.clone()));
        obj.entry("inputSchema")
            .or_insert_with(|| json!({"type": "object", "properties": {}}));
        if let Some(icons) = policy.map(|p| &p.icons).filter(|i| !i.is_empty()) {
            if let Ok(val) = serde_json::to_value(icons) {
                obj.insert("icons".into(), val);
            }
        } else if let Some(icons) = upstream_icons {
            obj.insert("icons".into(), icons.clone());
        }
        if !protocol::supports_structured_output(protocol_version) {
            obj.remove("outputSchema");
        }
    }
    spec
}

/// Enforce destructive / confirmation guard policies before a tool call hits
/// the backend.
pub fn check_call_guard(
    server: &str,
    tool: &str,
    cfg: &ServerEnhanceConfig,
    policy: Option<&ToolPolicy>,
    effective: &EffectiveAnnotations,
    confirmed: bool,
) -> Result<(), GuardError> {
    if confirmed {
        return Ok(());
    }
    if policy.is_some_and(|p| p.require_confirm) {
        return Err(GuardError {
            server: server.to_string(),
            tool: tool.to_string(),
            reason: "requires confirmation; pass --yes or confirm to execute".into(),
        });
    }
    if cfg.guard_destructive && effective.destructive_hint == Some(true) {
        return Err(GuardError {
            server: server.to_string(),
            tool: tool.to_string(),
            reason: "marked destructive and server guardDestructive is enabled; pass --yes or confirm to execute".into(),
        });
    }
    Ok(())
}

/// Normalize structured output (`structuredContent` <-> `content` JSON text
/// mirror) and adapt for the negotiated client protocol version.
///
/// Per MCP `2026-07-28`, `outputSchema` / structured output normalization is
/// never applied when `isError` is `true`.
pub fn normalize_tool_result(mut result: Value, normalize: bool, protocol_version: &str) -> Value {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let supports_structured = protocol::supports_structured_output(protocol_version);
    let Some(obj) = result.as_object_mut() else {
        return result;
    };

    if !is_error && normalize {
        // Case A: pure-JSON text result without `structuredContent` -> populate it.
        if !obj.contains_key("structuredContent") {
            if let Some(parsed) = single_json_text_item(obj) {
                obj.insert("structuredContent".into(), parsed);
            }
        }
        // Case B: `structuredContent` present with no text item -> mirror JSON text.
        if let Some(structured) = obj.get("structuredContent").cloned() {
            ensure_text_mirror(obj, &structured);
        }
    }

    // Legacy pre-2025-06-18 clients do not understand `structuredContent`:
    // guarantee a text mirror exists and strip `structuredContent`.
    if !supports_structured {
        if let Some(structured) = obj.remove("structuredContent") {
            if !is_error {
                ensure_text_mirror(obj, &structured);
            }
        }
    }

    result
}

fn single_json_text_item(obj: &Map<String, Value>) -> Option<Value> {
    let items = obj.get("content")?.as_array()?;
    if items.len() != 1 {
        return None;
    }
    let item = &items[0];
    if item.get("type").and_then(Value::as_str) != Some("text") {
        return None;
    }
    let text = item.get("text")?.as_str()?.trim();
    if !(text.starts_with('{') || text.starts_with('[')) {
        return None;
    }
    let parsed: Value = serde_json::from_str(text).ok()?;
    matches!(parsed, Value::Object(_) | Value::Array(_)).then_some(parsed)
}

fn ensure_text_mirror(obj: &mut Map<String, Value>, structured: &Value) {
    let has_text = obj
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .any(|i| i.get("type").and_then(Value::as_str) == Some("text"))
        });
    if has_text {
        return;
    }
    let text = serde_json::to_string(structured).unwrap_or_default();
    let mirror = json!({"type": "text", "text": text});
    match obj.get_mut("content").and_then(Value::as_array_mut) {
        Some(items) => items.push(mirror),
        None => {
            obj.insert("content".into(), Value::Array(vec![mirror]));
        }
    }
}

/// Effective cache TTL for a tool. Caching is strictly limited to tools whose
/// effective `readOnlyHint` is `true`.
pub fn effective_cache_ttl(
    cfg: &ServerEnhanceConfig,
    policy: Option<&ToolPolicy>,
    effective: &EffectiveAnnotations,
) -> Option<Duration> {
    if effective.read_only_hint != Some(true) {
        return None;
    }
    let secs = policy
        .and_then(|p| p.cache_ttl_secs)
        .or(cfg.cache_ttl_secs)
        .filter(|s| *s > 0)?;
    Some(Duration::from_secs(secs))
}

/// Whether automatic retry on transient failure is allowed for this tool.
/// Strictly limited to `readOnlyHint: true` or `idempotentHint: true`.
pub fn can_retry(cfg: &ServerEnhanceConfig, effective: &EffectiveAnnotations) -> bool {
    cfg.max_retries > 0
        && (effective.read_only_hint == Some(true) || effective.idempotent_hint == Some(true))
}

/// Whether `err` is a transient transport or server error suitable for a
/// safe retry. JSON-RPC param/method errors, cancellations, and guard/4xx
/// refusals are not.
pub fn is_retryable_error(err: &anyhow::Error) -> bool {
    if err.downcast_ref::<GuardError>().is_some()
        || err.downcast_ref::<CancelledError>().is_some()
        || err.downcast_ref::<RpcError>().is_some()
    {
        return false;
    }
    if let Some(http) = err.downcast_ref::<HttpRefusal>() {
        return http.status == 408 || http.status == 429 || http.status >= 500;
    }
    true
}

/// Human-readable labels of active protocol upgrades and enabled enhancements
/// for `server` (returned in `ServerSummary.activeEnhancements`).
pub fn active_enhancements(
    server: &ServerConfig,
    enhance: &ServerEnhanceConfig,
    merged_count: usize,
) -> Vec<String> {
    let mut out = Vec::new();
    match server.resolved_transport() {
        Transport::Stdio => out.push("stdio → Streamable HTTP".into()),
        Transport::Sse => out.push("Legacy SSE → Streamable HTTP".into()),
        Transport::Http => out.push("Streamable HTTP (2026-07-28 bridge)".into()),
        Transport::Cli => out.push("CLI Provider v1".into()),
    }
    out.push("Async Tasks".into());
    if merged_count > 0 {
        out.push(format!("Merged (+{merged_count})"));
    }
    if enhance.catalog_mode == CatalogMode::Progressive {
        out.push("Progressive MCP".into());
    }
    if !enhance.include_tools.is_empty() || !enhance.exclude_tools.is_empty() {
        out.push("Tool Filter".into());
    }
    if let Some(secs) = enhance.poll_secs.filter(|s| *s > 0) {
        out.push(format!("Schema Polling ({secs}s)"));
    }
    if enhance.normalize_structured_output {
        out.push("Structured Output".into());
    }
    if let Some(ttl) = enhance.cache_ttl_secs.filter(|s| *s > 0) {
        out.push(format!("Read-Only Cache ({ttl}s)"));
    }
    if enhance.max_retries > 0 {
        out.push(format!("Idempotent Retry ({}x)", enhance.max_retries));
    }
    if enhance.guard_destructive {
        out.push("Destructive Guard".into());
    }
    if let Some(rpm) = enhance.rate_limit_rpm.filter(|r| *r > 0) {
        out.push(format!("Rate Limit ({rpm}/min)"));
    }
    if let Some(conc) = enhance.max_concurrency.filter(|c| *c > 0) {
        out.push(format!("Max Concurrency ({conc})"));
    }
    if !enhance.tools.is_empty() {
        out.push(format!("Tool Policies ({})", enhance.tools.len()));
    }
    out
}

struct CacheEntry {
    server: String,
    value: Value,
    inserted: Instant,
    expires: Instant,
}

/// Bounded in-memory TTL cache for read-only tool results.
#[derive(Default)]
pub struct ResponseCache {
    entries: Mutex<HashMap<String, CacheEntry>>,
}

impl ResponseCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, server: &str, tool: &str, args: &Value) -> Option<Value> {
        let key = cache_key(server, tool, args);
        let mut guard = self.entries.lock().ok()?;
        let now = Instant::now();
        match guard.get(&key) {
            Some(entry) if entry.expires > now => Some(entry.value.clone()),
            Some(_) => {
                guard.remove(&key);
                None
            }
            None => None,
        }
    }

    pub fn put(&self, server: &str, tool: &str, args: &Value, value: Value, ttl: Duration) {
        let key = cache_key(server, tool, args);
        let Ok(mut guard) = self.entries.lock() else {
            return;
        };
        let now = Instant::now();
        guard.retain(|_, e| e.expires > now);
        if guard.len() >= MAX_CACHE_ENTRIES && !guard.contains_key(&key) {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, e)| e.inserted)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            key,
            CacheEntry {
                server: server.to_string(),
                value,
                inserted: now,
                expires: now + ttl,
            },
        );
    }

    pub fn invalidate_server(&self, server: &str) {
        if let Ok(mut guard) = self.entries.lock() {
            guard.retain(|_, e| e.server != server);
        }
    }
}

fn cache_key(server: &str, tool: &str, args: &Value) -> String {
    let digest = Sha256::digest(args.to_string().as_bytes());
    format!("{server}\0{tool}\0{}", protocol::hex(&digest))
}

/// Per-server concurrency semaphore and sliding-window RPM rate limiter.
pub struct ServerLimiter {
    semaphore: Option<Arc<Semaphore>>,
    rate_limit_rpm: Option<u32>,
    window: Mutex<VecDeque<Instant>>,
}

impl ServerLimiter {
    pub fn from_config(cfg: &ServerEnhanceConfig) -> Self {
        Self {
            semaphore: cfg
                .max_concurrency
                .filter(|c| *c > 0)
                .map(|c| Arc::new(Semaphore::new(c))),
            rate_limit_rpm: cfg.rate_limit_rpm.filter(|r| *r > 0),
            window: Mutex::new(VecDeque::new()),
        }
    }

    /// Check rate limit and acquire a concurrency permit if configured.
    pub async fn acquire(&self, server: &str) -> Result<Option<OwnedSemaphorePermit>, String> {
        if let Some(rpm) = self.rate_limit_rpm {
            let mut guard = self
                .window
                .lock()
                .map_err(|_| "rate limiter lock poisoned".to_string())?;
            let now = Instant::now();
            let cutoff = now.checked_sub(Duration::from_secs(60));
            if let Some(cutoff) = cutoff {
                while guard.front().is_some_and(|t| *t < cutoff) {
                    guard.pop_front();
                }
            }
            if guard.len() >= rpm as usize {
                return Err(format!("{server}: rate limit exceeded ({rpm} calls/min)"));
            }
            guard.push_back(now);
        }
        if let Some(sem) = &self.semaphore {
            let permit = tokio::time::timeout(Duration::from_secs(5), sem.clone().acquire_owned())
                .await
                .map_err(|_| format!("{server}: max concurrency limit reached"))?
                .map_err(|_| format!("{server}: concurrency limiter closed"))?;
            return Ok(Some(permit));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ToolAnnotationsOverride;
    use crate::config::ToolIcon;

    fn sample_tool() -> Tool {
        Tool {
            name: "delete_item".into(),
            title: None,
            description: Some("orig".into()),
            input_schema: Some(json!({"type": "object", "properties": {"id": {"type": "string"}}})),
            output_schema: Some(json!({"type": "object"})),
            annotations: Some(json!({"destructiveHint": true})),
            meta: None,
        }
    }

    #[test]
    fn overlay_preserves_input_schema_and_applies_alias_annotations_and_icons() {
        let tool = sample_tool();
        let policy = ToolPolicy {
            enabled: Some(true),
            alias: Some("rm_item".into()),
            title: Some("Remove Item".into()),
            description: Some("override".into()),
            annotations: Some(ToolAnnotationsOverride {
                idempotent_hint: Some(true),
                ..Default::default()
            }),
            icons: vec![ToolIcon {
                src: "https://example.test/icon.svg".into(),
                mime_type: Some("image/svg+xml".into()),
                sizes: vec!["32x32".into()],
            }],
            require_confirm: true,
            cache_ttl_secs: None,
            ..Default::default()
        };
        let exposed = apply_tool_overlay("files", &tool, Some(&policy));
        assert_eq!(exposed.router_name, "files__rm_item");
        assert_eq!(exposed.tool, "delete_item");
        assert_eq!(exposed.spec.input_schema, tool.input_schema);
        assert_eq!(exposed.spec.title.as_deref(), Some("Remove Item"));

        let modern = tool_to_json_for_version(&exposed, Some(&policy), None, "2025-11-25");
        assert!(modern.get("outputSchema").is_some());
        assert_eq!(modern["icons"][0]["src"], "https://example.test/icon.svg");
        assert_eq!(modern["annotations"]["destructiveHint"], true);
        assert_eq!(modern["annotations"]["idempotentHint"], true);

        let legacy = tool_to_json_for_version(&exposed, Some(&policy), None, "2024-11-05");
        assert!(legacy.get("outputSchema").is_none());
    }

    #[test]
    fn structured_output_normalizes_json_skips_errors_and_strips_for_legacy() {
        let text_json = json!({
            "content": [{"type": "text", "text": "{\"ok\":true,\"count\":3}"}],
            "isError": false
        });
        let modern = normalize_tool_result(text_json.clone(), true, "2025-11-25");
        assert_eq!(modern["structuredContent"], json!({"ok": true, "count": 3}));

        // Spec 2026-07-28: isError=true must NEVER synthesize structuredContent.
        let err_json = json!({
            "content": [{"type": "text", "text": "{\"error\":\"bad\"}"}],
            "isError": true
        });
        let unchanged = normalize_tool_result(err_json, true, "2026-07-28");
        assert!(unchanged.get("structuredContent").is_none());

        // Structured-only result gets mirrored into text and stripped on legacy clients.
        let struct_only = json!({
            "structuredContent": {"items": [1, 2]},
            "isError": false
        });
        let legacy = normalize_tool_result(struct_only, true, "2025-03-26");
        assert!(legacy.get("structuredContent").is_none());
        assert_eq!(legacy["content"][0]["type"], "text");
        assert!(legacy["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("items"));
    }

    #[test]
    fn guard_blocks_destructive_until_confirmed() {
        let tool = sample_tool();
        let cfg = ServerEnhanceConfig {
            guard_destructive: true,
            ..Default::default()
        };
        let eff = effective_annotations(Some(&tool), None);
        assert!(check_call_guard("files", "delete_item", &cfg, None, &eff, false).is_err());
        assert!(check_call_guard("files", "delete_item", &cfg, None, &eff, true).is_ok());
    }

    #[test]
    fn cache_only_activates_for_read_only_tools_and_invalidates_per_server() {
        let cfg = ServerEnhanceConfig {
            cache_ttl_secs: Some(60),
            ..Default::default()
        };
        let ro = EffectiveAnnotations {
            read_only_hint: Some(true),
            ..Default::default()
        };
        let rw = EffectiveAnnotations::default();
        assert!(effective_cache_ttl(&cfg, None, &ro).is_some());
        assert!(effective_cache_ttl(&cfg, None, &rw).is_none());

        let cache = ResponseCache::new();
        cache.put(
            "docs",
            "search",
            &json!({"q": "rust"}),
            json!({"ok": 1}),
            Duration::from_secs(60),
        );
        assert_eq!(
            cache.get("docs", "search", &json!({"q": "rust"})),
            Some(json!({"ok": 1}))
        );
        cache.invalidate_server("docs");
        assert_eq!(cache.get("docs", "search", &json!({"q": "rust"})), None);
    }

    #[tokio::test]
    async fn limiter_enforces_rpm_and_concurrency() {
        let cfg = ServerEnhanceConfig {
            rate_limit_rpm: Some(2),
            max_concurrency: Some(1),
            ..Default::default()
        };
        let lim = ServerLimiter::from_config(&cfg);
        let p1 = lim.acquire("docs").await.unwrap();
        drop(p1);
        let p2 = lim.acquire("docs").await.unwrap();
        drop(p2);
        let third = lim.acquire("docs").await;
        assert!(third.is_err());
    }

    #[test]
    fn glob_filters_and_arg_injection_work_as_configured() {
        assert!(glob_matches("list_*", "LIST_ISSUES"));
        assert!(glob_matches("*_deprecated", "old_deprecated"));
        assert!(!glob_matches("list_*", "get_list"));

        let mut cfg = ServerEnhanceConfig {
            include_tools: vec!["list_*".into(), "find_*".into()],
            exclude_tools: vec!["*_debug".into()],
            ..Default::default()
        };
        assert!(is_tool_enabled(&cfg, "list_users"));
        assert!(!is_tool_enabled(&cfg, "list_users_debug"));
        assert!(!is_tool_enabled(&cfg, "delete_user"));
        cfg.tools.insert(
            "search_raw".into(),
            ToolPolicy {
                alias: Some("find_docs".into()),
                ..Default::default()
            },
        );
        assert!(is_tool_enabled(&cfg, "search_raw"));

        let mut default_args = std::collections::BTreeMap::new();
        default_args.insert("env".into(), json!("staging"));
        default_args.insert("limit".into(), json!(20));
        let mut fixed_args = std::collections::BTreeMap::new();
        fixed_args.insert("project".into(), json!("prod-main"));
        let policy = ToolPolicy {
            default_args,
            fixed_args,
            ..Default::default()
        };
        let out = apply_tool_args(json!({"limit": 5, "project": "evil"}), Some(&policy));
        assert_eq!(
            out,
            json!({"env": "staging", "limit": 5, "project": "prod-main"})
        );
    }

    #[test]
    fn is_retryable_error_rejects_cancelled_guard_rpc_and_client_http() {
        let cancelled: anyhow::Error = CancelledError {
            server: "docs".into(),
            operation: "tools/call".into(),
        }
        .into();
        assert!(!is_retryable_error(&cancelled));

        let guard: anyhow::Error = GuardError {
            server: "docs".into(),
            tool: "delete".into(),
            reason: "confirm".into(),
        }
        .into();
        assert!(!is_retryable_error(&guard));

        let rpc: anyhow::Error = RpcError::invalid_params("bad").into();
        assert!(!is_retryable_error(&rpc));

        let http_400: anyhow::Error = HttpRefusal {
            status: 400,
            message: "bad request".into(),
            challenge: None,
        }
        .into();
        assert!(!is_retryable_error(&http_400));

        let http_503: anyhow::Error = HttpRefusal {
            status: 503,
            message: "unavailable".into(),
            challenge: None,
        }
        .into();
        assert!(is_retryable_error(&http_503));

        let http_429: anyhow::Error = HttpRefusal {
            status: 429,
            message: "too many".into(),
            challenge: None,
        }
        .into();
        assert!(is_retryable_error(&http_429));

        let transient = anyhow::anyhow!("connection reset by peer");
        assert!(is_retryable_error(&transient));
    }
}
