//! Human-friendly & AI-agent-compact terminal formatting, large-output
//! spill-to-file protection, and dynamic shell completion scripts for Loom's
//! CLI subcommands (`search`, `tools`, `call`, `skill`, `resource`, `prompt`,
//! `task`, `inspect`, `logs`, `shims`, `completions`, `__complete`).

use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Result;
use loom::audit::unix_ms;
use loom::commands;
use loom::commands::Match;
use loom::commands::OutputMode;
use loom::config::Config;
use loom::enhance;
use loom::saved;
use serde_json::json;
use serde_json::Value;

/// Default character budget for `text` output before spilling full payloads to
/// `<state_dir>/outputs/`.
pub const DEFAULT_MAX_TEXT_CHARS: usize = 24_000;

/// Format `GET /api/search` into ultra-compact 1-line-per-tool output:
/// `server/tool  [ro|destructive|confirm]  one-line desc  (req: --a, --b)`.
pub fn format_search_results(reply: &Value) -> String {
    let query = reply.get("query").and_then(Value::as_str).unwrap_or("");
    let total = reply
        .get("totalMatched")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let results = reply
        .get("results")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if results.is_empty() {
        return if query.is_empty() {
            "no enabled tools listed. open /Applications/loom.app to start the daemon, or add a server with `loom server add`."
                .into()
        } else {
            format!("no matching tools for \"{query}\".")
        };
    }

    let mut lines = Vec::with_capacity(results.len() + 1);
    for item in results {
        let server = item.get("server").and_then(Value::as_str).unwrap_or("-");
        let tool = item
            .get("tool")
            .or_else(|| item.get("backendName"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        let target = format!("{server}/{}", commands::kebab(tool));
        let tags = compact_tags(item, false);
        let desc = truncate_inline(
            item.get("description")
                .and_then(Value::as_str)
                .unwrap_or(""),
            90,
        );
        let reqs: Vec<&str> = item
            .get("requiredFlags")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        let mut parts = vec![target];
        if let Some(via) = origin_via(item) {
            parts.push(via);
        }
        if !tags.is_empty() {
            parts.push(format!("[{}]", tags.join("|")));
        }
        if !desc.is_empty() {
            parts.push(desc);
        }
        if !reqs.is_empty() {
            parts.push(format!("(req: {})", reqs.join(", ")));
        }
        lines.push(parts.join("  "));
    }
    if total > results.len() {
        lines.push(format!(
            "... showing {} of {total} matches (use --limit or --server to narrow)",
            results.len()
        ));
    }
    lines.join("\n")
}

/// Format `GET /api/tools` into ultra-compact 1-line-per-tool output without
/// wide table padding or shim columns (`loom tools --compact`).
pub fn format_tools_compact(tools: &[Value]) -> String {
    if tools.is_empty() {
        return "no tools listed. open /Applications/loom.app to start the daemon, or add a server with `loom server add`."
            .into();
    }
    let mut lines = Vec::with_capacity(tools.len());
    for tool in tools {
        let server = tool.get("server").and_then(Value::as_str).unwrap_or("-");
        let display = tool
            .get("alias")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| tool.get("backendName").and_then(Value::as_str))
            .or_else(|| tool.get("name").and_then(Value::as_str))
            .unwrap_or("-");
        let target = format!("{server}/{}", commands::kebab(display));
        let tags = compact_tags(tool, true);
        let desc = truncate_inline(
            tool.get("description")
                .and_then(Value::as_str)
                .unwrap_or(""),
            90,
        );
        let reqs: Vec<String> = tool
            .pointer("/inputSchema/required")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|r| format!("--{}", commands::kebab(r)))
                    .collect()
            })
            .unwrap_or_default();

        let mut parts = vec![target];
        if let Some(via) = origin_via(tool) {
            parts.push(via);
        }
        if !tags.is_empty() {
            parts.push(format!("[{}]", tags.join("|")));
        }
        if !desc.is_empty() {
            parts.push(desc);
        }
        if !reqs.is_empty() {
            parts.push(format!("(req: {})", reqs.join(", ")));
        }
        lines.push(parts.join("  "));
    }
    lines.join("\n")
}

fn origin_via(item: &Value) -> Option<String> {
    let server = item.get("server").and_then(Value::as_str)?;
    let origin = item
        .get("originSource")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    (origin != server).then(|| format!("via {origin}"))
}

/// Format `GET /api/tools/:server/:tool`, enriching `commands::format_describe`
/// with merged provider provenance (`via <originSource>`) and argument policy
/// overlays when present.
pub fn format_describe(detail: &Value) -> String {
    let base = commands::format_describe(detail);
    let mut extras = Vec::new();
    if let Some(tool) = detail.get("tool") {
        if let Some(via) = origin_via(tool) {
            extras.push(format!("origin      {via}"));
        }
    }
    if let Some(policy) = detail.get("policy").and_then(Value::as_object) {
        if let Some(def) = policy
            .get("defaultArgs")
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty())
        {
            let keys: Vec<&str> = def.keys().map(String::as_str).collect();
            extras.push(format!("defaultArgs {}", keys.join(", ")));
        }
        if let Some(fix) = policy
            .get("fixedArgs")
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty())
        {
            let keys: Vec<&str> = fix.keys().map(String::as_str).collect();
            extras.push(format!("fixedArgs   {}", keys.join(", ")));
        }
    }
    if extras.is_empty() {
        return base;
    }
    let mut out = Vec::new();
    let mut inserted = false;
    for line in base.lines() {
        out.push(line.to_string());
        if !inserted && line.starts_with("enabled") {
            out.extend(extras.iter().cloned());
            inserted = true;
        }
    }
    if !inserted {
        out.extend(extras);
    }
    out.join("\n")
}

/// Format `GET /api/auth/status` into a clean aligned table:
/// `SERVER  TRANSPORT  STATE  EXPIRES  NOTE`.
pub fn format_auth_status(reply: &Value) -> String {
    let servers = reply
        .get("servers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if servers.is_empty() {
        return "no servers configured.".into();
    }
    let mut rows: Vec<(String, String, String, String, String)> = Vec::with_capacity(servers.len());
    for s in servers {
        let name = s
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string();
        let transport = s
            .get("transport")
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string();
        let state = s
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("none")
            .to_string();
        let expires = s
            .get("expiresAt")
            .and_then(Value::as_i64)
            .map(format_utc_timestamp)
            .unwrap_or_else(|| "-".into());
        let note = s
            .get("error")
            .and_then(Value::as_str)
            .filter(|e| !e.is_empty())
            .map(str::to_string)
            .or_else(|| {
                s.get("url")
                    .and_then(Value::as_str)
                    .filter(|u| !u.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "-".into());
        rows.push((name, transport, state, expires, note));
    }

    let w0 = rows.iter().map(|r| r.0.len()).max().unwrap_or(6).max(6);
    let w1 = rows.iter().map(|r| r.1.len()).max().unwrap_or(9).max(9);
    let w2 = rows.iter().map(|r| r.2.len()).max().unwrap_or(5).max(5);
    let w3 = rows.iter().map(|r| r.3.len()).max().unwrap_or(7).max(7);

    let mut lines = Vec::with_capacity(rows.len() + 1);
    lines.push(format!(
        "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  NOTE",
        "SERVER", "TRANSPORT", "STATE", "EXPIRES"
    ));
    for (name, tr, st, exp, note) in rows {
        lines.push(format!(
            "{name:<w0$}  {tr:<w1$}  {st:<w2$}  {exp:<w3$}  {note}"
        ));
    }
    lines.join("\n")
}

pub fn format_utc_timestamp(at: i64) -> String {
    let days = at.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    let sod = at.rem_euclid(86_400);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        sod / 3_600,
        (sod % 3_600) / 60
    )
}

fn compact_tags(item: &Value, include_off: bool) -> Vec<&'static str> {
    let mut tags = Vec::new();
    if include_off && item.get("enabled").and_then(Value::as_bool) == Some(false) {
        tags.push("off");
    }
    if let Some(ann) = item.get("annotations").and_then(Value::as_object) {
        if ann.get("readOnlyHint").and_then(Value::as_bool) == Some(true) {
            tags.push("ro");
        }
        if ann.get("destructiveHint").and_then(Value::as_bool) == Some(true) {
            tags.push("destructive");
        }
    }
    if item.get("requireConfirm").and_then(Value::as_bool) == Some(true) {
        tags.push("confirm");
    }
    tags
}

fn truncate_inline(text: &str, max_chars: usize) -> String {
    let first = text.lines().next().unwrap_or("").trim();
    if first.chars().count() <= max_chars {
        return first.to_string();
    }
    let head: String = first.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", head.trim_end())
}

/// Format a `POST /api/call` `dryRun: true` preview response.
pub fn format_dry_run(reply: &Value, mode: OutputMode) -> String {
    match mode {
        OutputMode::Json => serde_json::to_string_pretty(reply).unwrap_or_default(),
        OutputMode::Raw => {
            serde_json::to_string_pretty(reply.get("arguments").unwrap_or(&Value::Null))
                .unwrap_or_default()
        }
        OutputMode::Text => {
            let server = reply.get("server").and_then(Value::as_str).unwrap_or("-");
            let tool = reply.get("tool").and_then(Value::as_str).unwrap_or("-");
            let backend = reply
                .get("backendTool")
                .and_then(Value::as_str)
                .unwrap_or(tool);
            let target = if backend != tool {
                format!("{server} {tool} (backend: {backend})")
            } else {
                format!("{server} {tool}")
            };
            let confirm = reply
                .get("requiresConfirm")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut lines = vec![
                format!("dry-run     {target}  [not executed]"),
                format!(
                    "confirm     {}",
                    if confirm {
                        "required (pass --yes to execute)"
                    } else {
                        "not required"
                    }
                ),
            ];
            let mut ann_tags = Vec::new();
            if let Some(ann) = reply.get("annotations").and_then(Value::as_object) {
                if ann.get("readOnlyHint").and_then(Value::as_bool) == Some(true) {
                    ann_tags.push("read-only");
                }
                if ann.get("destructiveHint").and_then(Value::as_bool) == Some(true) {
                    ann_tags.push("destructive");
                }
                if ann.get("idempotentHint").and_then(Value::as_bool) == Some(true) {
                    ann_tags.push("idempotent");
                }
                if ann.get("openWorldHint").and_then(Value::as_bool) == Some(true) {
                    ann_tags.push("open-world");
                }
            }
            if !ann_tags.is_empty() {
                lines.push(format!("annotations {}", ann_tags.join(", ")));
            }
            if let Some(cli_cmd) = reply.get("cliCommand").and_then(Value::as_str) {
                lines.push(format!("cli         {cli_cmd}"));
            }
            let args = serde_json::to_string_pretty(reply.get("arguments").unwrap_or(&json!({})))
                .unwrap_or_else(|_| "{}".into());
            lines.push(format!("arguments\n{args}"));
            lines.join("\n")
        }
    }
}

/// Format a `POST /api/call` `async: true` spawn response.
pub fn format_async_started(reply: &Value, mode: OutputMode) -> String {
    let task_id = reply
        .pointer("/task/taskId")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    match mode {
        OutputMode::Json => serde_json::to_string_pretty(reply).unwrap_or_default(),
        OutputMode::Raw => task_id.to_string(),
        OutputMode::Text => {
            let status = reply
                .pointer("/task/status")
                .and_then(Value::as_str)
                .unwrap_or("working");
            format!("taskId  {task_id}\nstatus  {status}\nnext    loom task wait {task_id}")
        }
    }
}

/// Format a structured JSON error payload for `stderr` when `--output json` is active.
pub fn format_call_error_json(
    reply: &Value,
    status: u16,
    exit_code: i32,
    server: &str,
    tool: &str,
) -> String {
    let kind = reply
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or(match status {
            401 => "auth_error",
            403 => "forbidden",
            404 => "not_found",
            422 => "invalid_flags",
            502 => "backend_error",
            0 => "daemon_unreachable",
            _ => "error",
        });
    let error = reply
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("the daemon refused the call");
    let srv = reply
        .get("server")
        .and_then(Value::as_str)
        .unwrap_or(server);
    let tl = reply.get("tool").and_then(Value::as_str).unwrap_or(tool);

    let mut out = json!({
        "ok": false,
        "exitCode": exit_code,
        "kind": kind,
        "error": error,
        "server": srv,
        "tool": tl,
    });
    for key in [
        "flag",
        "suggest",
        "removed",
        "missingRequired",
        "nextCommand",
        "schema",
        "serving",
    ] {
        if let Some(val) = reply.get(key).filter(|v| !v.is_null()) {
            out[key] = val.clone();
        }
    }
    serde_json::to_string_pretty(&out).unwrap_or_default()
}

/// Format a self-healing text error message for `stderr`, including inline
/// compact schema parameters on `422` and a copyable `nextCommand` hint.
pub fn format_call_error_text(reply: &Value, status: u16) -> String {
    let error = reply
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("the daemon refused the call");
    let mut lines = vec![format!("loom: {error}")];

    if status == 403 && reply.get("kind").and_then(Value::as_str) == Some("confirm_required") {
        lines.push("re-run with `--yes` to confirm execution.".into());
    }
    if let Some(missing) = reply
        .get("missingRequired")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let items: Vec<&str> = missing.iter().filter_map(Value::as_str).collect();
        if !items.is_empty() {
            lines.push(format!("missing: {}", items.join(", ")));
        }
    }
    if let Some(serving) = reply
        .get("serving")
        .and_then(Value::as_array)
        .filter(|s| !s.is_empty())
    {
        let names: Vec<&str> = serving.iter().filter_map(Value::as_str).collect();
        if !names.is_empty() {
            lines.push(format!("serving: {}", names.join(", ")));
        }
    }
    if let Some(schema) = reply
        .get("schema")
        .and_then(Value::as_array)
        .filter(|s| !s.is_empty())
    {
        lines.push("flags:".into());
        for param in schema.iter().take(24) {
            let flag = param.get("flag").and_then(Value::as_str).unwrap_or("-");
            let kind = param.get("type").and_then(Value::as_str).unwrap_or("json");
            let req = if param.get("required").and_then(Value::as_bool) == Some(true) {
                "required"
            } else {
                "optional"
            };
            let mut meta = format!("{kind}, {req}");
            if let Some(choices) = param.get("enum").and_then(Value::as_array) {
                let vals: Vec<String> = choices
                    .iter()
                    .map(|c| match c {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .collect();
                if !vals.is_empty() {
                    meta.push_str(&format!(", enum: {}", vals.join("|")));
                }
            }
            if let Some(def) = param.get("default") {
                meta.push_str(&format!(", default: {def}"));
            }
            if let Some(desc) = param
                .get("description")
                .and_then(Value::as_str)
                .filter(|d| !d.is_empty())
            {
                meta.push_str(&format!(" — {}", truncate_inline(desc, 72)));
            }
            lines.push(format!("  {flag:<18} {meta}"));
        }
        if schema.len() > 24 {
            lines.push(format!("  ... ({} more flags)", schema.len() - 24));
        }
    }
    if let Some(next) = reply
        .get("nextCommand")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("next: {next}"));
    }
    lines.join("\n")
}

/// Resolve the effective output character limit.
///
/// Precedence: `--no-truncate` > `--max-chars N` > `LOOM_MAX_OUTPUT_CHARS` >
/// mode default (`24_000` for `text`, unlimited for `raw`/`json`). `0` disables
/// truncation.
pub fn resolve_max_chars(
    mode: OutputMode,
    max_chars: Option<usize>,
    no_truncate: bool,
    env_override: Option<&str>,
) -> Option<usize> {
    if no_truncate {
        return None;
    }
    if let Some(n) = max_chars {
        return (n > 0).then_some(n);
    }
    if let Some(raw) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(n) = raw.parse::<usize>() {
            return (n > 0).then_some(n);
        }
    }
    match mode {
        OutputMode::Text => Some(DEFAULT_MAX_TEXT_CHARS),
        OutputMode::Json | OutputMode::Raw => None,
    }
}

/// Enforce `max_chars` by atomically spilling full output into a private `0600`
/// file under `<state_dir>/outputs/` and returning a concise head preview +
/// pointer (or valid JSON envelope when `mode == OutputMode::Json`).
pub fn apply_output_limit(
    rendered: String,
    mode: OutputMode,
    max_chars: Option<usize>,
    state_dir: &Path,
    server: &str,
    tool: &str,
) -> String {
    let Some(limit) = max_chars else {
        return rendered;
    };
    let total_chars = rendered.chars().count();
    if total_chars <= limit {
        return rendered;
    }
    let preview: String = rendered.chars().take(limit).collect();
    let preview_chars = preview.chars().count();
    let ext = if mode == OutputMode::Json
        || rendered.trim_start().starts_with('{')
        || rendered.trim_start().starts_with('[')
    {
        "json"
    } else {
        "txt"
    };
    let saved = spill_output_file(state_dir, server, tool, ext, &rendered);
    match (mode, saved) {
        (OutputMode::Json, Ok(path)) => serde_json::to_string_pretty(&json!({
            "truncated": true,
            "totalChars": total_chars,
            "previewChars": preview_chars,
            "savedTo": path.display().to_string(),
            "preview": preview,
        }))
        .unwrap_or(preview),
        (OutputMode::Json, Err(e)) => serde_json::to_string_pretty(&json!({
            "truncated": true,
            "totalChars": total_chars,
            "previewChars": preview_chars,
            "saveError": e.to_string(),
            "preview": preview,
        }))
        .unwrap_or(preview),
        (_, Ok(path)) => format!(
            "{preview}\n\n[loom: output truncated ({total_chars} -> {preview_chars} chars). Full output saved to: {}. Inspect with head/rg/jq or re-run with --max-chars 0]",
            path.display()
        ),
        (_, Err(e)) => format!(
            "{preview}\n\n[loom: output truncated ({total_chars} -> {preview_chars} chars); could not save spill file: {e}. Re-run with --max-chars 0]"
        ),
    }
}

fn spill_output_file(
    state_dir: &Path,
    server: &str,
    tool: &str,
    ext: &str,
    content: &str,
) -> Result<PathBuf> {
    let dir = state_dir.join("outputs");
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let ts = unix_ms();
    let srv = sanitize_filename_part(server);
    let tl = sanitize_filename_part(tool);
    let mut candidate = dir.join(format!("{ts}-{srv}-{tl}.{ext}"));
    let mut seq = 1u32;
    while candidate.exists() {
        candidate = dir.join(format!("{ts}-{srv}-{tl}-{seq}.{ext}"));
        seq += 1;
    }
    let tmp = PathBuf::from(format!(
        "{}.tmp.{}",
        candidate.display(),
        std::process::id()
    ));
    write_private_file(&tmp, content.as_bytes())?;
    std::fs::rename(&tmp, &candidate)?;
    Ok(candidate)
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    file.write_all(bytes)?;
    Ok(())
}

fn sanitize_filename_part(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "out".to_string()
    } else if trimmed.len() > 40 {
        trimmed[..40].to_string()
    } else {
        trimmed.to_string()
    }
}

/// Synthesize an offline `GET /api/skill` payload directly from `loom.json`
/// and any cached `schemas/` files on disk when the daemon is not running.
pub fn format_offline_skill(cfg: &Config, state_dir: &Path, server_filter: Option<&str>) -> Value {
    let enabled: Vec<_> = cfg.enabled().collect();
    let enabled_names: HashSet<&str> = enabled.iter().map(|s| s.name.as_str()).collect();
    let logical: Vec<_> = enabled
        .iter()
        .copied()
        .filter(|srv| {
            !srv.merge_target()
                .filter(|t| *t != srv.name.as_str())
                .is_some_and(|t| enabled_names.contains(t))
        })
        .collect();
    let matched: Vec<_> = match server_filter.filter(|s| !s.is_empty()) {
        Some(filter) => {
            let names: Vec<&str> = logical.iter().map(|s| s.name.as_str()).collect();
            match commands::match_name(filter, names) {
                Match::Found(s) => logical.into_iter().filter(|srv| srv.name == s).collect(),
                _ => Vec::new(),
            }
        }
        None => logical,
    };

    let schemas_dir = state_dir.join("schemas");
    let mut total_tools = 0usize;
    let mut server_lines = Vec::with_capacity(matched.len());
    for srv in &matched {
        let mut providers: Vec<_> = enabled
            .iter()
            .copied()
            .filter(|other| {
                other.name != srv.name && other.merge_target() == Some(srv.name.as_str())
            })
            .collect();
        providers.sort_by(|a, b| a.name.cmp(&b.name));

        let enh = cfg.enhance_for(&srv.name);
        let mut any_cached = false;
        let mut tool_names: HashSet<String> = HashSet::new();
        if let Some(cached) = saved::load(&schemas_dir, srv) {
            any_cached = true;
            for t in &cached.tools.tools {
                if enhance::is_tool_enabled(&enh, &t.name) {
                    tool_names.insert(t.name.clone());
                }
            }
        }
        for prov in providers {
            if let Some(cached) = saved::load(&schemas_dir, prov) {
                any_cached = true;
                for t in &cached.tools.tools {
                    if enhance::is_tool_enabled(&enh, &t.name) {
                        tool_names.insert(t.name.clone());
                    }
                }
            }
        }
        let n = tool_names.len();
        total_tools += n;
        let count_str = if any_cached {
            let tw = if n == 1 { "tool" } else { "tools" };
            format!(" ({n} {tw})")
        } else {
            String::new()
        };
        match srv
            .about
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(desc) => server_lines.push(format!("- `{}`{count_str} — {desc}", srv.name)),
            None => server_lines.push(format!("- `{}`{count_str}", srv.name)),
        }
    }

    let server_count = matched.len();
    let srv_word = if server_count == 1 {
        "server"
    } else {
        "servers"
    };
    let tool_word = if total_tools == 1 { "tool" } else { "tools" };

    let mut lines = vec![
        "# Loom Dynamic MCP CLI".to_string(),
        String::new(),
        "Discover and call live MCP tools on demand without dumping schemas into context. Schemas are validated live by the daemon on every call.".to_string(),
        String::new(),
        format!("## Enabled Servers ({server_count} {srv_word}, {total_tools} {tool_word})"),
    ];
    if server_lines.is_empty() {
        lines.push("- None enabled (add with `loom server add <name> -- <cmd>`).".into());
    } else {
        lines.extend(server_lines);
    }
    lines.push(String::new());
    lines.push("## Progressive Workflow".into());
    lines.push("1. Find tools: `loom search \"<keywords>\" [--server <name>]`".into());
    lines.push("2. Inspect live flags: `loom describe <server> <tool>`".into());
    lines.push("3. Validate without executing: `loom <server> <tool> --dry-run [flags]`".into());
    lines.push("4. Run with structured output: `loom <server> <tool> [flags] --output json` (pass `--yes` for guarded tools)".into());
    lines.push("5. Async jobs: `loom <server> <tool> --async [flags]` then `loom task wait <id>` / `loom task cancel <id>`".into());
    lines.push("6. Resources & prompts: `loom resource list|read <uri>`, `loom prompt list|get <server> <name>`".into());
    lines.push(String::new());
    lines.push("Refused calls return `kind`, `suggest`, `missingRequired`, `nextCommand`, and compact `schema` so you can fix flags in one turn.".into());

    let markdown = lines.join("\n");
    let estimated_tokens = markdown.len().div_ceil(4);
    json!({
        "markdown": markdown,
        "servers": server_count,
        "tools": total_tools,
        "estimatedTokens": estimated_tokens,
    })
}

/// Format `GET /api/resources` into a concise scannable list.
pub fn format_resources_list(resources: &[Value]) -> String {
    if resources.is_empty() {
        return "no resources listed.".into();
    }
    let mut lines = Vec::with_capacity(resources.len());
    for item in resources {
        let server = item.get("server").and_then(Value::as_str).unwrap_or("-");
        let uri = item.get("uri").and_then(Value::as_str).unwrap_or("-");
        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
        let mime = item.get("mimeType").and_then(Value::as_str).unwrap_or("");
        let mut parts = vec![format!("{server}  {uri}")];
        if !name.is_empty() {
            parts.push(name.to_string());
        }
        if !mime.is_empty() {
            parts.push(format!("[{mime}]"));
        }
        lines.push(parts.join("  "));
    }
    lines.join("\n")
}

/// Format `GET /api/resource-templates` into a concise scannable list.
pub fn format_resource_templates_list(templates: &[Value]) -> String {
    if templates.is_empty() {
        return "no resource templates listed.".into();
    }
    let mut lines = Vec::with_capacity(templates.len());
    for item in templates {
        let server = item.get("server").and_then(Value::as_str).unwrap_or("-");
        let tpl = item
            .get("uriTemplate")
            .and_then(Value::as_str)
            .unwrap_or("-");
        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
        let mime = item.get("mimeType").and_then(Value::as_str).unwrap_or("");
        let mut parts = vec![format!("{server}  {tpl}")];
        if !name.is_empty() {
            parts.push(name.to_string());
        }
        if !mime.is_empty() {
            parts.push(format!("[{mime}]"));
        }
        lines.push(parts.join("  "));
    }
    lines.join("\n")
}

/// Format `POST /api/resources/read` (`result` object) according to `mode`.
pub fn format_resource_read(result: &Value, mode: OutputMode) -> String {
    match mode {
        OutputMode::Json => serde_json::to_string_pretty(result).unwrap_or_default(),
        OutputMode::Raw => {
            let contents = result
                .get("contents")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let texts: Vec<&str> = contents
                .iter()
                .filter_map(|c| {
                    c.get("text")
                        .and_then(Value::as_str)
                        .or_else(|| c.get("blob").and_then(Value::as_str))
                })
                .collect();
            if texts.is_empty() {
                serde_json::to_string_pretty(result).unwrap_or_default()
            } else {
                texts.join("\n")
            }
        }
        OutputMode::Text => {
            let contents = result
                .get("contents")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if contents.is_empty() {
                return serde_json::to_string_pretty(result).unwrap_or_default();
            }
            let multi = contents.len() > 1;
            let mut chunks = Vec::with_capacity(contents.len());
            for item in contents {
                let header = if multi {
                    item.get("uri")
                        .and_then(Value::as_str)
                        .map(|u| format!("--- {u} ---\n"))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    chunks.push(format!("{header}{text}"));
                } else if let Some(blob) = item.get("blob").and_then(Value::as_str) {
                    let mime = item
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("application/octet-stream");
                    chunks.push(format!(
                        "{header}[blob {mime} ({} base64 chars); --output json shows it]",
                        blob.len()
                    ));
                } else {
                    chunks.push(format!(
                        "{header}{}",
                        serde_json::to_string_pretty(item).unwrap_or_default()
                    ));
                }
            }
            chunks.join("\n\n")
        }
    }
}

/// Format `GET /api/prompts` into a concise scannable list.
pub fn format_prompts_list(prompts: &[Value]) -> String {
    if prompts.is_empty() {
        return "no prompts listed.".into();
    }
    let mut lines = Vec::with_capacity(prompts.len());
    for item in prompts {
        let server = item.get("server").and_then(Value::as_str).unwrap_or("-");
        let name = item.get("name").and_then(Value::as_str).unwrap_or("-");
        let desc = truncate_inline(
            item.get("description")
                .and_then(Value::as_str)
                .unwrap_or(""),
            80,
        );
        let args: Vec<String> = item
            .get("arguments")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| {
                        let aname = a.get("name").and_then(Value::as_str)?;
                        let req = a.get("required").and_then(Value::as_bool) == Some(true);
                        Some(if req {
                            format!("{aname}*")
                        } else {
                            aname.to_string()
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut parts = vec![format!("{server}/{name}")];
        if !desc.is_empty() {
            parts.push(desc);
        }
        if !args.is_empty() {
            parts.push(format!("(args: {})", args.join(", ")));
        }
        lines.push(parts.join("  "));
    }
    lines.join("\n")
}

/// Format `POST /api/prompts/get` (`result` object) according to `mode`.
pub fn format_prompt_get(result: &Value, mode: OutputMode) -> String {
    match mode {
        OutputMode::Json => serde_json::to_string_pretty(result).unwrap_or_default(),
        OutputMode::Raw => {
            let messages = result
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut texts = Vec::new();
            for msg in messages {
                extract_prompt_content_text(msg.get("content"), &mut texts);
            }
            if texts.is_empty() {
                serde_json::to_string_pretty(result).unwrap_or_default()
            } else {
                texts.join("\n")
            }
        }
        OutputMode::Text => {
            let messages = result
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if messages.is_empty() {
                return serde_json::to_string_pretty(result).unwrap_or_default();
            }
            let mut blocks = Vec::with_capacity(messages.len());
            for msg in messages {
                let role = msg.get("role").and_then(Value::as_str).unwrap_or("message");
                let mut texts = Vec::new();
                extract_prompt_content_text(msg.get("content"), &mut texts);
                let body = if texts.is_empty() {
                    serde_json::to_string_pretty(msg.get("content").unwrap_or(&Value::Null))
                        .unwrap_or_default()
                } else {
                    texts.join("\n")
                };
                blocks.push(format!("[{role}]\n{body}"));
            }
            blocks.join("\n\n")
        }
    }
}

fn extract_prompt_content_text(content: Option<&Value>, out: &mut Vec<String>) {
    let Some(content) = content else {
        return;
    };
    match content {
        Value::String(s) => out.push(s.clone()),
        Value::Object(obj) => {
            if let Some(t) = obj.get("text").and_then(Value::as_str) {
                out.push(t.to_string());
            } else if let Some(kind) = obj.get("type").and_then(Value::as_str) {
                out.push(format!("[{kind}; --output json shows it]"));
            }
        }
        Value::Array(items) => {
            for item in items {
                extract_prompt_content_text(Some(item), out);
            }
        }
        _ => {}
    }
}

/// Format `GET /api/tasks` into a scannable table.
pub fn format_tasks_list(tasks: &[Value]) -> String {
    if tasks.is_empty() {
        return "no async tasks.".into();
    }
    let mut lines = Vec::with_capacity(tasks.len() + 1);
    lines.push(format!(
        "{:<10}  {:<10}  {:<28}  UPDATED",
        "TASK", "STATUS", "TARGET"
    ));
    for t in tasks {
        let id = t.get("taskId").and_then(Value::as_str).unwrap_or("-");
        let status = t.get("status").and_then(Value::as_str).unwrap_or("-");
        let server = t.get("server").and_then(Value::as_str).unwrap_or("-");
        let tool = t.get("tool").and_then(Value::as_str).unwrap_or("-");
        let target = format!("{server}/{tool}");
        let updated = t
            .get("updatedAt")
            .or_else(|| t.get("lastUpdatedAt"))
            .and_then(Value::as_u64)
            .map(format_hms_utc)
            .unwrap_or_else(|| "--:--:--".into());
        lines.push(format!("{id:<10}  {status:<10}  {target:<28}  {updated}"));
    }
    lines.join("\n")
}

/// Format `GET /api/tasks/:id` detail view.
pub fn format_task_detail(detail: &Value) -> String {
    let task = detail.get("task").unwrap_or(detail);
    let id = task.get("taskId").and_then(Value::as_str).unwrap_or("-");
    let status = task.get("status").and_then(Value::as_str).unwrap_or("-");
    let server = task.get("server").and_then(Value::as_str).unwrap_or("-");
    let tool = task.get("tool").and_then(Value::as_str).unwrap_or("-");
    let mut lines = vec![
        format!("taskId   {id}"),
        format!("status   {status}"),
        format!("target   {server}/{tool}"),
    ];
    if let Some(msg) = task
        .get("statusMessage")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("message  {msg}"));
    }
    if let Some(err) = detail
        .get("error")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("error    {err}"));
    }
    if let Some(result) = detail.get("result").filter(|v| !v.is_null()) {
        lines.push(String::new());
        lines.push(commands::format_call_result(result, OutputMode::Text));
    }
    lines.join("\n")
}

/// Format `GET /api/tools` into an aligned terminal table.
pub fn format_tools_table(tools: &[Value]) -> String {
    if tools.is_empty() {
        return "no tools listed. open /Applications/loom.app to start the daemon, or add a server with `loom server add`."
            .into();
    }
    let mut rows: Vec<(String, String, String, String, String)> = Vec::with_capacity(tools.len());
    for tool in tools {
        let server = tool
            .get("server")
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string();
        let backend = tool
            .get("backendName")
            .and_then(Value::as_str)
            .or_else(|| tool.get("name").and_then(Value::as_str))
            .unwrap_or("-");
        let alias = tool.get("alias").and_then(Value::as_str);
        let mut name = match alias {
            Some(a) if !a.is_empty() => format!("{a} ({backend})"),
            _ => backend.to_string(),
        };
        if let Some(via) = origin_via(tool) {
            name.push_str(&format!(" [{via}]"));
        }
        let shim = tool
            .get("shimCommand")
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string();
        let mut tags = Vec::new();
        if tool.get("enabled").and_then(Value::as_bool) == Some(false) {
            tags.push("off");
        }
        if let Some(ann) = tool.get("annotations").and_then(Value::as_object) {
            if ann.get("readOnlyHint").and_then(Value::as_bool) == Some(true) {
                tags.push("ro");
            }
            if ann.get("destructiveHint").and_then(Value::as_bool) == Some(true) {
                tags.push("destructive");
            }
            if ann.get("idempotentHint").and_then(Value::as_bool) == Some(true) {
                tags.push("idempotent");
            }
        }
        if tool.get("requireConfirm").and_then(Value::as_bool) == Some(true) {
            tags.push("confirm");
        }
        let tag_col = if tags.is_empty() {
            "-".to_string()
        } else {
            tags.join(",")
        };
        let desc = tool
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        rows.push((server, name, shim, tag_col, desc));
    }

    let w0 = rows.iter().map(|r| r.0.len()).max().unwrap_or(6).max(6);
    let w1 = rows.iter().map(|r| r.1.len()).max().unwrap_or(4).max(4);
    let w2 = rows.iter().map(|r| r.2.len()).max().unwrap_or(4).max(4);
    let w3 = rows.iter().map(|r| r.3.len()).max().unwrap_or(5).max(5);

    let mut lines = Vec::with_capacity(rows.len() + 1);
    lines.push(format!(
        "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  DESCRIPTION",
        "SERVER", "TOOL", "SHIM", "FLAGS"
    ));
    for (s, t, shim, flags, desc) in rows {
        lines.push(format!(
            "{s:<w0$}  {t:<w1$}  {shim:<w2$}  {flags:<w3$}  {desc}"
        ));
    }
    lines.join("\n")
}

/// Format `GET /api/servers/:name` into a crisp status report.
pub fn format_inspect(detail: &Value) -> String {
    let srv = detail.get("server").unwrap_or(detail);
    let mut lines = Vec::new();
    let name = srv.get("name").and_then(Value::as_str).unwrap_or("unknown");
    let status = srv
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let enabled = srv.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let transport = srv
        .get("transport")
        .and_then(Value::as_str)
        .unwrap_or("stdio");
    lines.push(format!(
        "{name}  [{status}{}]  ({transport})",
        if enabled { "" } else { ", disabled" }
    ));
    if let Some(about) = srv
        .get("about")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("about        {about}"));
    }
    if transport == "stdio" || transport == "cli" {
        let mut cmd = Vec::new();
        if let Some(c) = srv.get("command").and_then(Value::as_str) {
            cmd.push(c.to_string());
        }
        if let Some(args) = srv.get("args").and_then(Value::as_array) {
            for a in args.iter().filter_map(Value::as_str) {
                cmd.push(a.to_string());
            }
        }
        if !cmd.is_empty() {
            lines.push(format!("command      {}", cmd.join(" ")));
        }
        if transport == "cli" {
            if let Some(margs) = srv
                .get("manifestArgs")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                let items: Vec<&str> = margs.iter().filter_map(Value::as_str).collect();
                lines.push(format!("manifestArgs {}", items.join(" ")));
            }
            if let Some(cargs) = srv
                .get("callArgs")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                let items: Vec<&str> = cargs.iter().filter_map(Value::as_str).collect();
                lines.push(format!("callArgs     {}", items.join(" ")));
            }
        }
    } else if let Some(url) = srv.get("url").and_then(Value::as_str) {
        lines.push(format!("url          {url}"));
    }
    if let Some(target) = srv
        .get("mergeInto")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let ov = if srv.get("mergeOverride").and_then(Value::as_bool) == Some(true) {
            " (override)"
        } else {
            ""
        };
        lines.push(format!("merged into  {target}{ov}"));
    }
    if let Some(sources) = srv
        .get("mergedSources")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let items: Vec<&str> = sources.iter().filter_map(Value::as_str).collect();
        if !items.is_empty() {
            lines.push(format!("merged src   {}", items.join(", ")));
        }
    }
    let tool_count = srv.get("toolCount").and_then(Value::as_u64).unwrap_or(0);
    lines.push(format!("tools        {tool_count}"));
    if let Some(auth) = srv.get("auth").and_then(Value::as_object) {
        let state = auth.get("state").and_then(Value::as_str).unwrap_or("none");
        let err = auth
            .get("error")
            .and_then(Value::as_str)
            .map(|e| format!(" ({e})"))
            .unwrap_or_default();
        lines.push(format!("auth         {state}{err}"));
    }
    if let Some(stats) = srv.get("stats").and_then(Value::as_object) {
        let calls = stats.get("calls").and_then(Value::as_u64).unwrap_or(0);
        let errors = stats.get("errors").and_then(Value::as_u64).unwrap_or(0);
        let avg = stats
            .get("avgLatencyMs")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        lines.push(format!(
            "stats        {calls} calls, {errors} errors, avg {avg}ms"
        ));
    }
    if let Some(err) = srv
        .get("lastError")
        .and_then(Value::as_str)
        .filter(|e| !e.is_empty())
    {
        lines.push(format!("last error   {err}"));
    }
    if let Some(active) = srv.get("activeEnhancements").and_then(Value::as_array) {
        let items: Vec<&str> = active.iter().filter_map(Value::as_str).collect();
        if !items.is_empty() {
            lines.push(format!("enhancements {}", items.join(" · ")));
        }
    }
    if let Some(enh) = srv.get("enhance").and_then(Value::as_object) {
        let mut settings = Vec::new();
        if enh
            .get("normalizeStructuredOutput")
            .and_then(Value::as_bool)
            == Some(true)
        {
            settings.push("normalize-output=on".to_string());
        }
        if enh.get("guardDestructive").and_then(Value::as_bool) == Some(true) {
            settings.push("guard-destructive=on".to_string());
        }
        if let Some(v) = srv
            .get("pollSecs")
            .or_else(|| enh.get("pollSecs"))
            .and_then(Value::as_u64)
        {
            settings.push(format!("poll-secs={v}"));
        }
        if let Some(v) = enh.get("cacheTtlSecs").and_then(Value::as_u64) {
            settings.push(format!("cache-ttl={v}s"));
        }
        if let Some(v) = enh
            .get("maxRetries")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
        {
            settings.push(format!("max-retries={v}"));
        }
        if let Some(v) = enh.get("maxConcurrency").and_then(Value::as_u64) {
            settings.push(format!("max-concurrency={v}"));
        }
        if let Some(v) = enh.get("rateLimitRpm").and_then(Value::as_u64) {
            settings.push(format!("rate-limit={v}/min"));
        }
        if let Some(v) = srv
            .get("callSecs")
            .or_else(|| enh.get("callSecs"))
            .and_then(Value::as_u64)
        {
            settings.push(format!("call-secs={v}s"));
        }
        if let Some(mode) = enh
            .get("catalogMode")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty() && *m != "full")
        {
            settings.push(format!("catalog-mode={mode}"));
        }
        if let Some(inc) = enh
            .get("includeTools")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            let globs: Vec<&str> = inc.iter().filter_map(Value::as_str).collect();
            if !globs.is_empty() {
                settings.push(format!("include-tools={}", globs.join(",")));
            }
        }
        if let Some(exc) = enh
            .get("excludeTools")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            let globs: Vec<&str> = exc.iter().filter_map(Value::as_str).collect();
            if !globs.is_empty() {
                settings.push(format!("exclude-tools={}", globs.join(",")));
            }
        }
        if !settings.is_empty() {
            lines.push(format!("policies     {}", settings.join(", ")));
        }
    }
    lines.join("\n")
}

/// Format `GET /api/traces` into a scannable log feed.
pub fn format_logs(traces: &[Value]) -> String {
    if traces.is_empty() {
        return "no trace entries yet.".into();
    }
    let mut lines = Vec::with_capacity(traces.len());
    for entry in traces {
        let ts = entry
            .get("timestamp")
            .and_then(Value::as_u64)
            .map(format_hms_utc)
            .unwrap_or_else(|| "--:--:--".into());
        let source = entry.get("source").and_then(Value::as_str).unwrap_or("-");
        let server = entry.get("server").and_then(Value::as_str).unwrap_or("-");
        let target = match entry.get("tool").and_then(Value::as_str) {
            Some(tool) if !tool.is_empty() => format!("{server}/{tool}"),
            _ => {
                let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("event");
                format!("{server} ({kind})")
            }
        };
        let status = entry.get("status").and_then(Value::as_str).unwrap_or("-");
        let duration = entry.get("durationMs").and_then(Value::as_u64).unwrap_or(0);
        let mut extras = Vec::new();
        if entry.get("cached").and_then(Value::as_bool) == Some(true) {
            extras.push("cached".to_string());
        }
        if let Some(retries) = entry
            .get("retries")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
        {
            extras.push(format!("retries={retries}"));
        }
        if let Some(summary) = entry
            .get("summary")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            extras.push(summary.to_string());
        } else if let Some(args) = entry
            .get("argsPreview")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            extras.push(args.to_string());
        }
        let tail = if extras.is_empty() {
            String::new()
        } else {
            format!("  {}", extras.join(" · "))
        };
        lines.push(format!(
            "{ts}  {source:<6}  {status:<10}  {duration:>4}ms  {target}{tail}"
        ));
    }
    lines.join("\n")
}

/// Format `GET /api/shims` or `POST /api/shims/sync`.
pub fn format_shims_list(report: &Value) -> String {
    let dir = report.get("dir").and_then(Value::as_str).unwrap_or("");
    let mode = report.get("shimMode").and_then(Value::as_str).unwrap_or("");
    let path_export = report
        .get("pathExport")
        .and_then(Value::as_str)
        .unwrap_or("");
    let shims = report
        .get("shims")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut lines = Vec::new();
    if !dir.is_empty() {
        lines.push(format!("dir   {dir}"));
    }
    if !mode.is_empty() {
        lines.push(format!("mode  {mode}"));
    }
    if !path_export.is_empty() {
        lines.push(format!("path  {path_export}"));
    }
    if shims.is_empty() {
        if mode == "off" {
            lines.push(
                "shims are off. run `loom shims mode server` or `loom shims mode all` to enable."
                    .into(),
            );
        } else {
            lines.push(
                "no shims generated yet. run `loom shims sync` with the daemon running.".into(),
            );
        }
        return lines.join("\n");
    }
    lines.push(String::new());
    let w_name = shims
        .iter()
        .filter_map(|s| s.get("name").and_then(Value::as_str))
        .map(str::len)
        .max()
        .unwrap_or(4)
        .max(4);
    lines.push(format!("{:<w_name$}  {:<6}  COMMAND", "SHIM", "KIND"));
    for s in &shims {
        let name = s.get("name").and_then(Value::as_str).unwrap_or("-");
        let kind = s.get("kind").and_then(Value::as_str).unwrap_or("-");
        let cmd = s.get("command").and_then(Value::as_str).unwrap_or("-");
        lines.push(format!("{name:<w_name$}  {kind:<6}  {cmd}"));
    }
    lines.join("\n")
}

/// Format completion candidates from `POST /api/complete` (one per line).
pub fn format_completion_candidates(candidates: &[Value]) -> String {
    candidates
        .iter()
        .filter_map(|c| c.get("value").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Generate a dynamic shell completion script that queries `loom __complete`
/// live at Tab-completion time (never baking static tool schemas into the
/// shell rc file).
pub fn completion_script(shell: &str) -> Result<String> {
    match shell {
        "zsh" => Ok(ZSH_COMPLETION.to_string()),
        "bash" => Ok(BASH_COMPLETION.to_string()),
        "fish" => Ok(FISH_COMPLETION.to_string()),
        other => anyhow::bail!("unsupported shell {other}: expected zsh, bash, or fish"),
    }
}

const ZSH_COMPLETION: &str = r#"#compdef loom
# Dynamic completion for loom & thin shims — queries the running daemon via `loom __complete`.

_loom_complete() {
  local -a subcmds candidates
  subcmds=(
    'search:Search live enabled tools across servers'
    'call:Call a live MCP tool with schema-checked flags'
    'tools:List live tools across enabled servers'
    'describe:Show live schema, annotations, and diff for one tool'
    'inspect:Show live health, auth, stats, and enhancements for one server'
    'skill:Generate a compact AGENTS.md/SKILL.md guide for enabled servers'
    'resource:List, inspect templates, or read MCP resources'
    'prompt:List or render MCP prompts'
    'task:Inspect, wait on, or cancel async tasks'
    'logs:Inspect recent proxy audit traces'
    'shims:Manage thin PATH shims'
    'server:Add, import, merge, login, remove, list, enable, or enhance servers'
    'auth:Inspect centralized OAuth and credential status'
    'tool:Configure per-tool overlays and guards'
    'mcp:Print MCP client configuration entry'
    'status:Show daemon and server status'
    'reload:Reload loom.json'
    'serve:Run the proxy daemon'
    'completions:Generate shell completion scripts'
  )

  if (( CURRENT == 2 )); then
    _describe 'command' subcmds
    local srv_out
    srv_out="$(loom __complete "${words[2]}" 2>/dev/null)"
    if [[ -n "$srv_out" ]]; then
      candidates=("${(@f)srv_out}")
      compadd -a candidates
    fi
    return
  fi

  local sub="${words[2]}"
  case "$sub" in
    shims)
      if (( CURRENT == 3 )); then
        compadd list path sync mode clean
      elif [[ "${words[3]}" == "mode" ]]; then
        compadd server all off
      fi
      ;;
    server)
      if (( CURRENT == 3 )); then
        compadd list add add-url add-cli import merge unmerge login logout remove enable disable enhance
      elif [[ "${words[3]}" == "import" ]]; then
        compadd claude
      elif [[ "${words[3]}" == (merge|unmerge|login|logout|remove|enable|disable|enhance) ]]; then
        local out
        out="$(loom __complete "${words[CURRENT]}" 2>/dev/null)"
        if [[ -n "$out" ]]; then
          candidates=("${(@f)out}")
          compadd -a candidates
        fi
      fi
      ;;
    auth)
      compadd status
      ;;
    tool)
      compadd enable disable policy
      ;;
    completions)
      compadd zsh bash fish
      ;;
    tools)
      local out
      out="$(loom __complete "${words[3]}" 2>/dev/null)"
      if [[ -n "$out" ]]; then
        candidates=("${(@f)out}")
        compadd -a candidates
      fi
      ;;
    call|describe|inspect|resource|resources|prompt|prompts|task|tasks|*)
      local -a query
      query=("${words[@]:1:$((CURRENT-1))}")
      local out
      out="$(loom __complete "${query[@]}" 2>/dev/null)"
      if [[ -n "$out" ]]; then
        candidates=("${(@f)out}")
        compadd -a candidates
      fi
      ;;
  esac
}

_loom_shim_complete() {
  local cmd="${words[1]}"
  local shim_path
  shim_path="$(command -v "$cmd" 2>/dev/null)"
  local -a prefix query candidates
  if [[ -f "$shim_path" ]] && grep -q '# loom-managed-shim' "$shim_path" 2>/dev/null; then
    local exec_line
    exec_line="$(grep '^exec ' "$shim_path" | head -n 1)"
    local -a tokens
    tokens=("${(@Q)${(z)exec_line}}")
    # exec <bin> call <server> [<tool>] "$@"
    if [[ "${tokens[3]}" == "call" ]]; then
      prefix=("${tokens[4]}")
      if [[ -n "${tokens[5]}" && "${tokens[5]}" != '$@' ]]; then
        prefix+=("${tokens[5]}")
      fi
    fi
  fi
  if (( ${#prefix} == 0 )); then
    prefix=("$cmd")
  fi
  query=("${prefix[@]}" "${words[@]:1:$((CURRENT-1))}")
  local out
  out="$(loom __complete "${query[@]}" 2>/dev/null)"
  if [[ -n "$out" ]]; then
    candidates=("${(@f)out}")
    compadd -a candidates
  fi
}

compdef _loom_complete loom
if [[ -d "${LOOM_HOME:-$HOME/.config/loom}/shims" ]]; then
  for _loom_s in "${LOOM_HOME:-$HOME/.config/loom}/shims/"*(N); do
    [[ -f "$_loom_s" ]] && compdef _loom_shim_complete "${_loom_s:t}"
  done
  unset _loom_s
fi
"#;

const BASH_COMPLETION: &str = r#"# Dynamic completion for loom & thin shims — queries the running daemon via `loom __complete`.

_loom_complete() {
  local cur sub
  cur="${COMP_WORDS[COMP_CWORD]}"
  if [[ ${COMP_CWORD} -eq 1 ]]; then
    local srvs
    srvs="$(loom __complete "${cur}" 2>/dev/null)"
    COMPREPLY=( $(compgen -W "search call tools describe inspect skill resource prompt task logs shims server auth tool mcp status reload serve completions ${srvs}" -- "${cur}") )
    return 0
  fi

  sub="${COMP_WORDS[1]}"
  case "${sub}" in
    shims)
      if [[ ${COMP_CWORD} -eq 2 ]]; then
        COMPREPLY=( $(compgen -W "list path sync mode clean" -- "${cur}") )
      elif [[ "${COMP_WORDS[2]}" == "mode" ]]; then
        COMPREPLY=( $(compgen -W "server all off" -- "${cur}") )
      fi
      ;;
    server)
      if [[ ${COMP_CWORD} -eq 2 ]]; then
        COMPREPLY=( $(compgen -W "list add add-url add-cli import merge unmerge login logout remove enable disable enhance" -- "${cur}") )
      elif [[ "${COMP_WORDS[2]}" == "import" ]]; then
        COMPREPLY=( $(compgen -W "claude" -- "${cur}") )
      elif [[ "${COMP_WORDS[2]}" =~ ^(merge|unmerge|login|logout|remove|enable|disable|enhance)$ ]]; then
        local out
        out="$(loom __complete "${cur}" 2>/dev/null)"
        COMPREPLY=( $(compgen -W "${out}" -- "${cur}") )
      fi
      ;;
    auth)
      COMPREPLY=( $(compgen -W "status" -- "${cur}") )
      ;;
    tool)
      COMPREPLY=( $(compgen -W "enable disable policy" -- "${cur}") )
      ;;
    completions)
      COMPREPLY=( $(compgen -W "zsh bash fish" -- "${cur}") )
      ;;
    tools)
      local out
      out="$(loom __complete "${cur}" 2>/dev/null)"
      COMPREPLY=( $(compgen -W "${out}" -- "${cur}") )
      ;;
    call|describe|inspect|resource|resources|prompt|prompts|task|tasks|*)
      local -a query
      query=("${COMP_WORDS[@]:1:${COMP_CWORD}}")
      local out
      out="$(loom __complete "${query[@]}" 2>/dev/null)"
      COMPREPLY=( $(compgen -W "${out}" -- "${cur}") )
      ;;
  esac
}

_loom_shim_complete() {
  local cur cmd shim_path
  cur="${COMP_WORDS[COMP_CWORD]}"
  cmd="${COMP_WORDS[0]}"
  shim_path="$(command -v "${cmd}" 2>/dev/null)"
  local -a prefix query
  if [[ -f "${shim_path}" ]] && grep -q '# loom-managed-shim' "${shim_path}" 2>/dev/null; then
    local line
    line="$(grep '^exec ' "${shim_path}" | head -n 1)"
    eval "set -- ${line#exec }"
    if [[ "$2" == "call" && -n "$3" ]]; then
      prefix=("$3")
      if [[ -n "$4" && "$4" != '$@' ]]; then
        prefix+=("$4")
      fi
    fi
  fi
  if [[ ${#prefix[@]} -eq 0 ]]; then
    prefix=("${cmd}")
  fi
  query=("${prefix[@]}" "${COMP_WORDS[@]:1:${COMP_CWORD}}")
  local out
  out="$(loom __complete "${query[@]}" 2>/dev/null)"
  COMPREPLY=( $(compgen -W "${out}" -- "${cur}") )
}

complete -F _loom_complete loom
if [[ -d "${LOOM_HOME:-$HOME/.config/loom}/shims" ]]; then
  for _loom_s in "${LOOM_HOME:-$HOME/.config/loom}/shims/"*; do
    [[ -f "$_loom_s" ]] && complete -F _loom_shim_complete "$(basename "$_loom_s")"
  done
  unset _loom_s
fi
"#;

const FISH_COMPLETION: &str = r#"# Dynamic completion for loom & thin shims — queries the running daemon via `loom __complete`.

function __loom_live_complete
  set -l tokens (commandline -opc)
  set -l cur (commandline -ct)
  if test (count $tokens) -ge 2
    set -l args $tokens[2..-1] $cur
    loom __complete $args 2>/dev/null
  else
    loom __complete $cur 2>/dev/null
  end
end

function __loom_shim_complete
  set -l tokens (commandline -opc)
  set -l cur (commandline -ct)
  set -l cmd $tokens[1]
  set -l shim_path (command -s $cmd 2>/dev/null)
  set -l prefix $cmd
  if test -f "$shim_path"; and grep -q '# loom-managed-shim' "$shim_path" 2>/dev/null
    set -l parts (string match -ra "'[^']*'" (grep '^exec ' "$shim_path" | head -n 1))
    if test (count $parts) -ge 2
      set -l srv (string trim -c "'" $parts[2])
      if test (count $parts) -ge 3
        set -l tl (string trim -c "'" $parts[3])
        set prefix $srv $tl
      else
        set prefix $srv
      end
    end
  end
  set -l rest $tokens[2..-1]
  loom __complete $prefix $rest $cur 2>/dev/null
end

complete -c loom -f -n "__fish_use_subcommand" -a "search call tools describe inspect skill resource prompt task logs shims server auth tool mcp status reload serve completions (__loom_live_complete)"
complete -c loom -f -n "not __fish_use_subcommand; and not __fish_seen_subcommand_from shims server auth tool completions" -a "(__loom_live_complete)"
complete -c loom -f -n "__fish_seen_subcommand_from shims; and not __fish_seen_subcommand_from mode" -a "list path sync mode clean"
complete -c loom -f -n "__fish_seen_subcommand_from shims; and __fish_seen_subcommand_from mode" -a "server all off"
complete -c loom -f -n "__fish_seen_subcommand_from server; and not __fish_seen_subcommand_from import merge unmerge login logout remove enable disable enhance" -a "list add add-url add-cli import merge unmerge login logout remove enable disable enhance"
complete -c loom -f -n "__fish_seen_subcommand_from server; and __fish_seen_subcommand_from import" -a "claude"
complete -c loom -f -n "__fish_seen_subcommand_from server; and __fish_seen_subcommand_from merge unmerge login logout remove enable disable enhance" -a "(__loom_live_complete)"
complete -c loom -f -n "__fish_seen_subcommand_from auth" -a "status"
complete -c loom -f -n "__fish_seen_subcommand_from tool" -a "enable disable policy"
complete -c loom -f -n "__fish_seen_subcommand_from completions" -a "zsh bash fish"

set -l __loom_shims_dir (test -n "$LOOM_HOME"; and echo "$LOOM_HOME/shims"; or echo "$HOME/.config/loom/shims")
if test -d "$__loom_shims_dir"
  for __loom_s in $__loom_shims_dir/*
    if test -f "$__loom_s"
      complete -c (basename "$__loom_s") -f -a "(__loom_shim_complete)"
    end
  end
end
"#;

fn format_hms_utc(ms: u64) -> String {
    let secs = (ms / 1000) % 86_400;
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn formats_tools_table_with_annotations_and_alias() {
        let tools = vec![json!({
            "server": "github",
            "backendName": "delete_repo",
            "alias": "rm_repo",
            "shimCommand": "github-rm-repo",
            "enabled": true,
            "requireConfirm": true,
            "annotations": {"destructiveHint": true},
            "description": "Delete a repository"
        })];
        let table = format_tools_table(&tools);
        assert!(table.contains("github"), "{table}");
        assert!(table.contains("rm_repo (delete_repo)"), "{table}");
        assert!(table.contains("github-rm-repo"), "{table}");
        assert!(table.contains("destructive,confirm"), "{table}");
    }

    #[test]
    fn formats_inspect_and_logs() {
        let inspect = format_inspect(&json!({
            "server": {
                "name": "docs",
                "enabled": true,
                "status": "connected",
                "transport": "stdio",
                "command": "python3",
                "args": ["fake.py"],
                "toolCount": 4,
                "auth": {"state": "none"},
                "stats": {"calls": 12, "errors": 1, "avgLatencyMs": 23},
                "activeEnhancements": ["stdio → Streamable HTTP", "Destructive Guard"],
                "enhance": {"guardDestructive": true, "cacheTtlSecs": 30}
            }
        }));
        assert!(inspect.contains("docs  [connected]"), "{inspect}");
        assert!(
            inspect.contains("12 calls, 1 errors, avg 23ms"),
            "{inspect}"
        );
        assert!(inspect.contains("Destructive Guard"), "{inspect}");

        let logs = format_logs(&[json!({
            "timestamp": 3_661_000,
            "source": "cli",
            "server": "docs",
            "tool": "search",
            "status": "ok",
            "durationMs": 14,
            "cached": true,
            "retries": 0,
            "summary": "cache hit"
        })]);
        assert!(logs.contains("01:01:01"), "{logs}");
        assert!(logs.contains("docs/search"), "{logs}");
        assert!(logs.contains("cached"), "{logs}");
    }

    #[test]
    fn completion_scripts_query_live_daemon() {
        for shell in ["zsh", "bash", "fish"] {
            let script = completion_script(shell).unwrap();
            assert!(script.contains("loom __complete"), "{shell}: {script}");
            assert!(script.contains("search"), "{shell}: {script}");
            assert!(script.contains("skill"), "{shell}: {script}");
            assert!(script.contains("resource"), "{shell}: {script}");
            assert!(script.contains("prompt"), "{shell}: {script}");
            assert!(script.contains("task"), "{shell}: {script}");
            assert!(script.contains("loom-managed-shim"), "{shell}: {script}");
        }
        let fish = completion_script("fish").unwrap();
        assert!(fish.contains("string match -ra \"'[^']*'\""), "{fish}");
        assert!(completion_script("powershell").is_err());

        // Empty-state copy references Loom.app, not deprecated direct `loom serve`.
        for msg in [
            format_search_results(&json!({"query": "", "totalMatched": 0, "results": []})),
            format_tools_compact(&[]),
            format_tools_table(&[]),
        ] {
            assert!(msg.contains("loom.app"), "{msg}");
            assert!(!msg.contains("`loom serve`"), "{msg}");
        }
    }

    #[test]
    fn formats_compact_search_and_tools_one_line_per_tool() {
        let search = format_search_results(&json!({
            "query": "issue",
            "totalMatched": 3,
            "results": [{
                "server": "github",
                "tool": "create_issue",
                "description": "Open a new issue\nsecond line ignored",
                "annotations": {"destructiveHint": false},
                "requireConfirm": true,
                "requiredFlags": ["--owner", "--title"]
            }]
        }));
        assert!(
            search.contains(
                "github/create-issue  [confirm]  Open a new issue  (req: --owner, --title)"
            ),
            "{search}"
        );
        assert!(search.contains("showing 1 of 3"), "{search}");

        let compact = format_tools_compact(&[json!({
            "server": "docs",
            "backendName": "search_pages",
            "alias": "find",
            "enabled": true,
            "annotations": {"readOnlyHint": true},
            "description": "Search docs",
            "inputSchema": {"required": ["q"]}
        })]);
        assert_eq!(compact, "docs/find  [ro]  Search docs  (req: --q)");
    }

    #[test]
    fn spill_to_file_protects_context_with_private_permissions_and_valid_json() {
        assert_eq!(
            resolve_max_chars(OutputMode::Text, None, false, None),
            Some(DEFAULT_MAX_TEXT_CHARS)
        );
        assert_eq!(resolve_max_chars(OutputMode::Raw, None, false, None), None);
        assert_eq!(resolve_max_chars(OutputMode::Json, None, false, None), None);
        assert_eq!(
            resolve_max_chars(OutputMode::Text, Some(500), false, None),
            Some(500)
        );
        assert_eq!(
            resolve_max_chars(OutputMode::Text, Some(500), true, None),
            None
        );
        assert_eq!(
            resolve_max_chars(OutputMode::Json, None, false, Some("100")),
            Some(100)
        );
        assert_eq!(
            resolve_max_chars(OutputMode::Text, None, false, Some("0")),
            None
        );

        let dir = std::env::temp_dir().join(format!("loom-spill-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let big = "x".repeat(500);

        let out_txt = apply_output_limit(
            big.clone(),
            OutputMode::Text,
            Some(50),
            &dir,
            "docs",
            "search",
        );
        assert!(
            out_txt.contains("output truncated (500 -> 50 chars)"),
            "{out_txt}"
        );
        assert!(out_txt.contains("--max-chars 0"), "{out_txt}");

        let out_json = apply_output_limit(
            format!("{{\"data\":\"{}\"}}", "y".repeat(500)),
            OutputMode::Json,
            Some(40),
            &dir,
            "docs",
            "search",
        );
        let parsed: Value = serde_json::from_str(&out_json).unwrap();
        assert_eq!(parsed["truncated"], true);
        assert_eq!(parsed["previewChars"], 40);
        let saved = PathBuf::from(parsed["savedTo"].as_str().unwrap());
        assert!(saved.exists());
        assert!(std::fs::read_to_string(&saved).unwrap().len() > 500);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&saved).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "spill file must be 0600, got {mode:o}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn formats_self_healing_errors_for_json_and_text() {
        let reply = json!({
            "kind": "unknown_flag",
            "error": "docs search: --limt is not a flag; did you mean --limit",
            "server": "docs",
            "tool": "search",
            "flag": "limt",
            "suggest": "limit",
            "removed": false,
            "nextCommand": "loom call docs search --limit 5",
            "schema": [{"name": "limit", "flag": "--limit", "type": "integer", "required": false}]
        });
        let err_json: Value =
            serde_json::from_str(&format_call_error_json(&reply, 422, 2, "docs", "search"))
                .unwrap();
        assert_eq!(err_json["ok"], false);
        assert_eq!(err_json["exitCode"], 2);
        assert_eq!(err_json["suggest"], "limit");
        assert_eq!(err_json["schema"][0]["flag"], "--limit");

        let err_txt = format_call_error_text(&reply, 422);
        assert!(err_txt.contains("--limit"), "{err_txt}");
        assert!(
            err_txt.contains("next: loom call docs search --limit 5"),
            "{err_txt}"
        );
    }

    #[test]
    fn formats_merged_provenance_shaping_inspect_and_auth_status() {
        let search = format_search_results(&json!({
            "query": "approval",
            "totalMatched": 1,
            "results": [{
                "server": "dbhub",
                "tool": "submit_approval",
                "originSource": "opscli",
                "description": "Submit SQL approval",
                "requireConfirm": true,
                "requiredFlags": ["--sql"]
            }]
        }));
        assert!(
            search.contains("dbhub/submit-approval  via opscli  [confirm]"),
            "{search}"
        );

        let compact = format_tools_compact(&[json!({
            "server": "dbhub",
            "backendName": "submit_approval",
            "originSource": "opscli",
            "enabled": true,
            "description": "Submit SQL approval"
        })]);
        assert!(
            compact.contains("dbhub/submit-approval  via opscli"),
            "{compact}"
        );

        let table = format_tools_table(&[json!({
            "server": "dbhub",
            "backendName": "submit_approval",
            "originSource": "opscli",
            "shimCommand": "dbhub-submit-approval",
            "enabled": true,
            "description": "Submit SQL approval"
        })]);
        assert!(table.contains("submit_approval [via opscli]"), "{table}");

        let described = format_describe(&json!({
            "tool": {
                "name": "dbhub__submit_approval",
                "server": "dbhub",
                "originSource": "opscli",
                "enabled": true
            },
            "policy": {
                "defaultArgs": {"limit": 20},
                "fixedArgs": {"env": "prod"}
            }
        }));
        assert!(described.contains("origin      via opscli"), "{described}");
        assert!(described.contains("defaultArgs limit"), "{described}");
        assert!(described.contains("fixedArgs   env"), "{described}");

        let inspect = format_inspect(&json!({
            "server": {
                "name": "dbhub",
                "enabled": true,
                "status": "connected",
                "transport": "http",
                "url": "https://dbhub.example.com/mcp",
                "toolCount": 12,
                "mergedSources": ["opscli"],
                "enhance": {
                    "catalogMode": "progressive",
                    "includeTools": ["list_*", "get_*"],
                    "excludeTools": ["debug_*"]
                }
            }
        }));
        assert!(inspect.contains("merged src   opscli"), "{inspect}");
        assert!(inspect.contains("catalog-mode=progressive"), "{inspect}");
        assert!(inspect.contains("include-tools=list_*,get_*"), "{inspect}");
        assert!(inspect.contains("exclude-tools=debug_*"), "{inspect}");

        let auth = format_auth_status(&json!({
            "servers": [
                {
                    "name": "dbhub",
                    "transport": "http",
                    "state": "signed-in",
                    "expiresAt": 1_767_225_600,
                    "url": "https://dbhub.example.com/mcp"
                },
                {
                    "name": "opscli",
                    "transport": "cli",
                    "state": "none"
                }
            ]
        }));
        assert!(auth.contains("SERVER"), "{auth}");
        assert!(auth.contains("dbhub"), "{auth}");
        assert!(auth.contains("signed-in"), "{auth}");
        assert!(auth.contains("2026-01-01 00:00 UTC"), "{auth}");
        assert!(auth.contains("opscli"), "{auth}");
    }

    #[test]
    fn formats_shims_list_with_mode_and_off_state() {
        let server_list = format_shims_list(&json!({
            "dir": "/tmp/shims",
            "shimMode": "server",
            "pathExport": "export PATH=\"/tmp/shims:$PATH\"",
            "shims": [{
                "name": "docs",
                "kind": "server",
                "server": "docs",
                "command": "loom call docs"
            }]
        }));
        assert!(server_list.contains("mode  server"), "{server_list}");
        assert!(server_list.contains("docs"), "{server_list}");

        let off_list = format_shims_list(&json!({
            "dir": "/tmp/shims",
            "shimMode": "off",
            "pathExport": "export PATH=\"/tmp/shims:$PATH\"",
            "shims": []
        }));
        assert!(off_list.contains("mode  off"), "{off_list}");
        assert!(off_list.contains("shims are off"), "{off_list}");
    }

    #[test]
    fn format_offline_skill_folds_enabled_merge_into_providers() {
        use loom::backend::ListedTools;
        use loom::config::ServerConfig;
        use loom::config::Transport;
        use loom::protocol::Tool;

        let dir =
            std::env::temp_dir().join(format!("loom-offline-skill-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schemas = dir.join("schemas");

        let mut target = ServerConfig::blank();
        target.name = "db".into();
        target.command = Some("db-mcp".into());
        target.about = Some("Database hub".into());

        let mut prov = ServerConfig::blank();
        prov.name = "ops".into();
        prov.transport = Transport::Cli;
        prov.command = Some("ops-cli".into());
        prov.merge_into = Some("db".into());

        let tool = |name: &str| Tool {
            name: name.into(),
            title: None,
            description: None,
            input_schema: None,
            output_schema: None,
            annotations: None,
            meta: None,
        };
        saved::save(
            &schemas,
            &target,
            &saved::Saved {
                tools: ListedTools::from_tools(vec![tool("query"), tool("list_tables")]),
                previous: None,
                changed_at: None,
            },
        )
        .unwrap();
        saved::save(
            &schemas,
            &prov,
            &saved::Saved {
                tools: ListedTools::from_tools(vec![tool("submit_approval"), tool("query")]),
                previous: None,
                changed_at: None,
            },
        )
        .unwrap();

        let cfg = Config {
            servers: vec![target, prov],
            ..Config::default()
        };
        let skill = format_offline_skill(&cfg, &dir, None);
        assert_eq!(skill["servers"], 1, "{skill}");
        assert_eq!(skill["tools"], 3, "{skill}");
        let md = skill["markdown"].as_str().unwrap();
        assert!(md.contains("- `db` (3 tools) — Database hub"), "{md}");
        assert!(!md.contains("- `ops`"), "{md}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
