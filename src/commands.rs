//! Turning a live tool schema into a command line.
//!
//! MCP tells a client that the list changed and nothing more. A tool can
//! gain or lose a field and keep its name. A command compiled from last
//! week's schema cannot notice, so the check happens at the call, against
//! the schema the daemon has now. This module is that check, and the help
//! text that prints the same schema. It does not talk to a backend.

use std::collections::BTreeMap;

use anyhow::Result;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;

/// One tool as the daemon is serving it. `schema` is the backend's
/// `inputSchema`, untouched.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandSpec {
    pub server: String,
    pub tool: String,
    pub router_name: String,
    pub description: String,
    pub schema: Value,
}

/// What the person typed after the tool name.
#[derive(Debug, Clone, PartialEq)]
pub struct Invocation {
    pub flags: BTreeMap<String, Value>,
    pub positionals: Vec<String>,
    pub help: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    pub router_name: String,
    pub arguments: Value,
}

/// A flag the live schema does not have. The message names it, so the
/// person can see which part of the old command died.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlagError {
    pub message: String,
}

impl std::fmt::Display for FlagError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FlagError {}

pub fn router_name(server: &str, tool: &str) -> String {
    crate::names::router_name(server, tool)
}

/// `github__create_issue` and `github create-issue` name the same tool.
/// The separator form is what an MCP client sees. The space form is what a
/// person types, with `_` written as `-`.
pub fn resolve<'a>(specs: &'a [CommandSpec], words: &[&str]) -> Option<&'a CommandSpec> {
    let joined = words.join(" ");
    if let Some(found) = specs.iter().find(|s| s.router_name == joined) {
        return Some(found);
    }
    let typed = words
        .iter()
        .map(|w| w.replace('-', "_"))
        .collect::<Vec<_>>()
        .join("__");
    specs.iter().find(|s| s.router_name == typed)
}

/// Read flags from the words after the tool name.
///
/// `--title "a b"` is a string. `--limit 3` is a number when the token is a
/// number. `--dry-run` is true. `--no-dry-run` is false. A `--` ends flags.
pub fn parse_flags(words: &[String]) -> Result<Invocation> {
    let mut flags = BTreeMap::new();
    let mut positionals = Vec::new();
    let mut help = false;
    let mut i = 0;
    let mut ended = false;
    while i < words.len() {
        let word = &words[i];
        if !ended && word == "--" {
            ended = true;
            i += 1;
            continue;
        }
        if !ended && (word == "--help" || word == "-h") {
            help = true;
            i += 1;
            continue;
        }
        if !ended {
            if let Some(name) = word.strip_prefix("--") {
                if name.is_empty() {
                    anyhow::bail!("a flag needs a name");
                }
                let (key, value) = take_flag(name, words, &mut i)?;
                flags.insert(key, value);
                continue;
            }
        }
        positionals.push(word.clone());
        i += 1;
    }
    Ok(Invocation {
        flags,
        positionals,
        help,
    })
}

fn take_flag(name: &str, words: &[String], i: &mut usize) -> Result<(String, Value)> {
    if let Some(rest) = name.strip_prefix("no-") {
        if !rest.is_empty() && !rest.contains('=') {
            *i += 1;
            return Ok((flag_key(rest), Value::Bool(false)));
        }
    }
    if let Some((key, raw)) = name.split_once('=') {
        *i += 1;
        return Ok((flag_key(key), parse_value(raw)));
    }
    let key = flag_key(name);
    let next = words.get(*i + 1);
    if let Some(next) = next {
        if !next.starts_with("--") {
            *i += 2;
            return Ok((key, parse_value(next)));
        }
    }
    *i += 1;
    Ok((key, Value::Bool(true)))
}

/// `--dry-run` fills the schema property `dry_run`.
fn flag_key(name: &str) -> String {
    name.replace('-', "_")
}

fn parse_value(raw: &str) -> Value {
    if let Ok(n) = raw.parse::<i64>() {
        return json!(n);
    }
    if let Ok(n) = raw.parse::<f64>() {
        if raw.contains('.') {
            return json!(n);
        }
    }
    if raw == "true" {
        return Value::Bool(true);
    }
    if raw == "false" {
        return Value::Bool(false);
    }
    Value::String(raw.to_string())
}

/// Check `invocation` against the schema the daemon has now.
///
/// A flag the schema no longer has is an error naming that flag. A flag the
/// schema just gained is accepted. A required property with no flag and no
/// default is an error. The returned object is what `tools/call` sends.
pub fn check(
    spec: &CommandSpec,
    invocation: &Invocation,
) -> std::result::Result<Checked, FlagError> {
    if !invocation.positionals.is_empty() {
        return Err(flag_err(format!(
            "{} takes flags, not {}",
            spec.router_name,
            invocation.positionals.join(" ")
        )));
    }
    let props = properties(&spec.schema);
    let required = required_of(&spec.schema);
    let mut arguments = Map::new();
    for (flag, value) in &invocation.flags {
        if !props.contains_key(flag) {
            return Err(flag_err(format!(
                "{router} has no --{flag}; the schema no longer has it",
                router = spec.router_name,
                flag = flag.replace('_', "-")
            )));
        }
        let converted = coerce(flag, value, props.get(flag).unwrap());
        arguments.insert(flag.clone(), converted);
    }
    for name in &required {
        if arguments.contains_key(name) {
            continue;
        }
        if let Some(default) = props.get(name).and_then(|p| p.get("default")) {
            arguments.insert(name.clone(), default.clone());
            continue;
        }
        return Err(flag_err(format!(
            "{router} needs --{flag}",
            router = spec.router_name,
            flag = name.replace('_', "-")
        )));
    }
    Ok(Checked {
        router_name: spec.router_name.clone(),
        arguments: Value::Object(arguments),
    })
}

fn flag_err(message: String) -> FlagError {
    FlagError { message }
}

fn properties(schema: &Value) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    let Some(props) = schema.get("properties").and_then(|p| p.as_object()) else {
        return out;
    };
    for (name, spec) in props {
        out.insert(name.clone(), spec.clone());
    }
    out
}

fn required_of(schema: &Value) -> Vec<String> {
    schema
        .get("required")
        .and_then(|r| r.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// A number typed as a string is still a number when the schema says so.
/// Anything else is sent as the person typed it. The backend validates.
fn coerce(flag: &str, value: &Value, property: &Value) -> Value {
    let Some(kind) = property.get("type").and_then(|t| t.as_str()) else {
        return value.clone();
    };
    match (kind, value) {
        ("integer" | "number", Value::String(s)) => s.parse::<f64>().map_or_else(
            |_| value.clone(),
            |n| {
                if kind == "integer" {
                    json!(n as i64)
                } else {
                    json!(n)
                }
            },
        ),
        ("boolean", Value::String(s)) if s == "true" || s == "false" => json!(s == "true"),
        _ => {
            let _ = flag;
            value.clone()
        }
    }
}

/// Help is the schema, not a file someone wrote.
pub fn help_text(spec: &CommandSpec) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "loom {}",
        spec.router_name.replace("__", " ").replace('_', "-")
    ));
    if !spec.description.is_empty() {
        lines.push(String::new());
        lines.push(spec.description.clone());
    }
    let props = properties(&spec.schema);
    if props.is_empty() {
        lines.push(String::new());
        lines.push("no arguments".into());
        return lines.join("\n");
    }
    lines.push(String::new());
    let required = required_of(&spec.schema);
    for (name, spec) in &props {
        let flag = name.replace('_', "-");
        let kind = spec.get("type").and_then(|t| t.as_str()).unwrap_or("value");
        let need = if required.iter().any(|r| r == name) {
            "required"
        } else {
            "optional"
        };
        let about = spec
            .get("description")
            .and_then(|d| d.as_str())
            .unwrap_or("");
        let tail = if about.is_empty() {
            format!("{kind}, {need}")
        } else {
            format!("{kind}, {need}. {about}")
        };
        lines.push(format!("  --{flag:<16} {tail}"));
    }
    lines.join("\n")
}

/// One shim per tool. A shim does not know the schema. It execs `loom call`,
/// which reads the schema the daemon has now. A stale shim still works.
pub fn shim(loom: &str, spec: &CommandSpec) -> String {
    let server = shell_quote(&spec.server);
    let tool = shell_quote(&spec.tool);
    let loom = shell_quote(loom);
    format!("#!/bin/sh\nexec {loom} call {server} {tool} \"$@\"\n")
}

/// The file name a person runs: `github-create-issue`.
pub fn shim_name(spec: &CommandSpec) -> String {
    format!("{}-{}", spec.server, spec.tool).replace('_', "-")
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(schema: Value) -> CommandSpec {
        CommandSpec {
            server: "github".into(),
            tool: "create_issue".into(),
            router_name: "github__create_issue".into(),
            description: "open an issue".into(),
            schema,
        }
    }

    fn grown() -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": {"type": "string", "description": "the title"},
                "limit": {"type": "integer", "description": "how many"}
            },
            "required": ["title"]
        })
    }

    #[test]
    fn a_flag_the_schema_just_gained_is_accepted() {
        let spec = spec(grown());
        let invocation =
            parse_flags(&["--title".into(), "bug".into(), "--limit".into(), "3".into()]).unwrap();
        let checked = check(&spec, &invocation).unwrap();
        assert_eq!(checked.arguments["title"], "bug");
        assert_eq!(checked.arguments["limit"], 3);
        assert_eq!(checked.router_name, "github__create_issue");
    }

    #[test]
    fn a_flag_the_schema_dropped_is_refused_by_name() {
        let spec = spec(json!({
            "type": "object",
            "properties": {"title": {"type": "string"}},
            "required": ["title"]
        }));
        let invocation =
            parse_flags(&["--title".into(), "bug".into(), "--limit".into(), "3".into()]).unwrap();
        let err = check(&spec, &invocation).unwrap_err();
        assert!(
            err.message.contains("--limit"),
            "the refusal names the flag that died: {err}"
        );
        assert!(err.message.contains("no longer"), "{err}");
    }

    #[test]
    fn a_required_flag_with_no_default_is_required() {
        let spec = spec(grown());
        let invocation = parse_flags(&["--limit".into(), "1".into()]).unwrap();
        let err = check(&spec, &invocation).unwrap_err();
        assert!(err.message.contains("--title"), "{err}");
    }

    #[test]
    fn help_is_the_schema_including_a_field_that_just_appeared() {
        let text = help_text(&spec(grown()));
        assert!(text.contains("--limit"), "{text}");
        assert!(text.contains("how many"), "{text}");
        assert!(text.contains("github create-issue"), "{text}");
    }

    #[test]
    fn the_space_form_and_the_router_name_resolve_to_the_same_tool() {
        let specs = vec![spec(grown())];
        let by_router = resolve(&specs, &["github__create_issue"]).unwrap();
        let by_words = resolve(&specs, &["github", "create-issue"]).unwrap();
        assert_eq!(by_router.router_name, by_words.router_name);
    }

    #[test]
    fn a_shim_asks_rather_than_carrying_a_schema() {
        let text = shim("/usr/local/bin/loom", &spec(grown()));
        assert!(text.contains("call 'github' 'create_issue'"), "{text}");
        assert!(
            !text.contains("inputSchema") && !text.contains("\"limit\""),
            "a shim must not bake in the schema: {text}"
        );
        assert_eq!(shim_name(&spec(grown())), "github-create-issue");
    }
}
