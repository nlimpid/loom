//! A command line bound to a live tool schema.
//!
//! `loom call github create-issue --title bug` sends its words to the
//! daemon, and the daemon binds them here against the schema it has now.
//! Binding needs the schema: whether `--draft` takes the next word, whether
//! `0123` is a number or a string, and whether an unknown flag is an error
//! all depend on it. This module does not talk to a backend.

use std::collections::BTreeMap;
use std::time::SystemTime;

use serde_json::Map;
use serde_json::Number;
use serde_json::Value;

use crate::pool::ExposedTool;
use crate::protocol::Tool;
use crate::schema_diff;

/// What the words asked for.
#[derive(Debug, Clone, PartialEq)]
pub enum Bound {
    /// `--help`: the schema as text. Nothing is called.
    Help(String),
    /// The `arguments` of `tools/call`, and `--output` when it was given
    /// after the tool name and the schema has no `output` property.
    Call {
        arguments: Value,
        output: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlagErrorKind {
    UnknownFlag,
    Missing,
    BadValue,
    Ambiguous,
}

impl FlagErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnknownFlag => "unknown_flag",
            Self::Missing => "missing",
            Self::BadValue => "bad_value",
            Self::Ambiguous => "ambiguous",
        }
    }
}

/// A refusal. The fields are the 422 body.
#[derive(Debug, Clone, PartialEq)]
pub struct FlagError {
    pub kind: FlagErrorKind,
    pub message: String,
    /// The flag as typed, without `--`.
    pub flag: Option<String>,
    /// The listed property a typo was probably meant to be.
    pub suggest: Option<String>,
    /// The flag was in the schema before its last change.
    pub removed: bool,
}

impl std::fmt::Display for FlagError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FlagError {}

/// How a typed name compares: lowercase, `_` as `-`, and camelCase split,
/// so `create_issue`, `create-issue` and `createIssue` are one name.
pub fn kebab(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    let mut prev: Option<char> = None;
    for c in name.chars() {
        if c.is_uppercase() && prev.is_some_and(|p| p.is_lowercase() || p.is_ascii_digit()) {
            out.push('-');
        }
        if c == '_' {
            out.push('-');
        } else {
            out.extend(c.to_lowercase());
        }
        prev = Some(c);
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Match<'a> {
    Found(&'a str),
    /// Two listed names fold to what was typed. Both are named.
    Ambiguous(Vec<&'a str>),
    None,
}

/// Find `typed` among `listed`. An exact match wins; otherwise the folded
/// forms must match exactly one listed name.
pub fn match_name<'a, I>(typed: &str, listed: I) -> Match<'a>
where
    I: IntoIterator<Item = &'a str>,
{
    let listed: Vec<&str> = listed.into_iter().collect();
    if let Some(exact) = listed.iter().find(|l| **l == typed) {
        return Match::Found(exact);
    }
    let folded = kebab(typed);
    let hits: Vec<&str> = listed.into_iter().filter(|l| kebab(l) == folded).collect();
    match hits.len() {
        0 => Match::None,
        1 => Match::Found(hits[0]),
        _ => Match::Ambiguous(hits),
    }
}

/// The listed name a typo was probably meant to be.
pub fn suggest<'a, I>(typed: &str, listed: I) -> Option<&'a str>
where
    I: IntoIterator<Item = &'a str>,
{
    let typed = kebab(typed);
    let limit = (typed.chars().count() / 3).max(1);
    listed
        .into_iter()
        .map(|l| (distance(&typed, &kebab(l)), l))
        .filter(|(d, _)| *d <= limit)
        .min_by_key(|(d, _)| *d)
        .map(|(_, l)| l)
}

fn distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut diag = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let up = row[j + 1];
            row[j + 1] = (up + 1).min(row[j] + 1).min(diag + usize::from(ca != cb));
            diag = up;
        }
    }
    row[b.len()]
}

/// The same tool in the list before its server's last schema change, and
/// when loom saw that change. It words an unknown flag and marks new ones
/// in help.
pub type Previous<'a> = Option<(&'a Tool, SystemTime)>;

/// Bind the words after the tool name to `tool`'s input schema. `base`
/// is `--json`, the arguments the flags are laid over.
pub fn bind(
    tool: &ExposedTool,
    argv: &[String],
    base: Option<&Value>,
    previous: Previous,
) -> Result<Bound, FlagError> {
    let schema = input_schema(tool);
    let props = properties(&schema);
    let names: Vec<&str> = props.keys().map(|k| k.as_str()).collect();
    let mut args = match base {
        None => Map::new(),
        Some(Value::Object(obj)) => obj.clone(),
        Some(_) => return Err(bad_value("json", "--json must be a JSON object".into())),
    };
    let mut output = None;
    let mut i = 0;
    while i < argv.len() {
        let word = &argv[i];
        i += 1;
        let Some(body) = word.strip_prefix("--").filter(|b| !b.is_empty()) else {
            if word == "-h" {
                return Ok(Bound::Help(help_text(tool, previous)));
            }
            return Err(FlagError {
                kind: FlagErrorKind::BadValue,
                message: format!("{} takes flags, not {word}", display_name(tool)),
                flag: None,
                suggest: None,
                removed: false,
            });
        };
        let (name, inline) = match body.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (body, None),
        };
        let prop = match match_name(name, names.iter().copied()) {
            Match::Found(p) => p,
            Match::Ambiguous(both) => {
                return Err(FlagError {
                    kind: FlagErrorKind::Ambiguous,
                    message: format!("--{name} could be {}", flags_of(&both).join(" or ")),
                    flag: Some(name.to_string()),
                    suggest: None,
                    removed: false,
                })
            }
            Match::None => {
                // `--no-x` is `x = false` when `x` is a boolean.
                let negated = name
                    .strip_prefix("no-")
                    .filter(|_| inline.is_none())
                    .and_then(|rest| match match_name(rest, names.iter().copied()) {
                        Match::Found(p) if scalar_type(&props[p]) == Some("boolean") => Some(p),
                        _ => None,
                    });
                if let Some(p) = negated {
                    args.insert(p.to_string(), Value::Bool(false));
                    continue;
                }
                // loom's own options, when the schema does not use the name.
                match name {
                    "help" => return Ok(Bound::Help(help_text(tool, previous))),
                    "output" => {
                        let value = take(name, inline, argv, &mut i)?;
                        if value != "text" && value != "json" {
                            return Err(bad_value(
                                name,
                                format!("--output is text or json, not {value}"),
                            ));
                        }
                        output = Some(value);
                        continue;
                    }
                    "json" => {
                        let value = take(name, inline, argv, &mut i)?;
                        // A file or stdin is the CLI's to read, and it reads
                        // them only before the tool name.
                        let parsed: Option<Map<String, Value>> = serde_json::from_str(&value).ok();
                        let Some(obj) = parsed else {
                            return Err(bad_value(
                                name,
                                "--json after the tool name takes an inline JSON object; \
                                 put --json @file or --json - before the server name"
                                    .into(),
                            ));
                        };
                        for (k, v) in obj {
                            args.entry(k).or_insert(v);
                        }
                        continue;
                    }
                    _ => {}
                }
                if refuses_unknown(&schema, &props) {
                    return Err(unknown_flag(tool, name, previous));
                }
                // An open schema: send it under the name typed.
                let value = match inline {
                    Some(v) => json_or_string(&v),
                    None => match argv.get(i).filter(|n| !n.starts_with("--")) {
                        Some(next) => {
                            i += 1;
                            json_or_string(next)
                        }
                        None => Value::Bool(true),
                    },
                };
                args.insert(name.to_string(), value);
                continue;
            }
        };
        let spec = &props[prop];
        let value = match scalar_type(spec) {
            Some("boolean") => match inline.as_deref() {
                None | Some("true") => Value::Bool(true),
                Some("false") => Value::Bool(false),
                Some(other) => {
                    return Err(bad_value(
                        name,
                        format!("--{name} is true or false, not {other}"),
                    ))
                }
            },
            Some("array") => {
                let raw = take(name, inline, argv, &mut i)?;
                let items = spec.get("items").cloned().unwrap_or(Value::Null);
                match scalar_type(&items) {
                    Some(kind @ ("string" | "integer" | "number" | "boolean")) => {
                        let item = coerce(name, kind, &raw)?;
                        check_enum(name, &items, &item)?;
                        let slot = args
                            .entry(prop.to_string())
                            .or_insert_with(|| Value::Array(Vec::new()));
                        if !slot.is_array() {
                            *slot = Value::Array(Vec::new());
                        }
                        slot.as_array_mut().unwrap().push(item);
                        continue;
                    }
                    // An item that is an object, or an array that names no
                    // item type, is one JSON value. Repeating the flag
                    // appends those too; the last one used to replace the rest.
                    _ => {
                        let item = json_or_string(&raw);
                        let slot = args
                            .entry(prop.to_string())
                            .or_insert_with(|| Value::Array(Vec::new()));
                        if !slot.is_array() {
                            *slot = Value::Array(Vec::new());
                        }
                        slot.as_array_mut().unwrap().push(item);
                        continue;
                    }
                }
            }
            Some(kind @ ("string" | "integer" | "number")) => {
                coerce(name, kind, &take(name, inline, argv, &mut i)?)?
            }
            _ => json_or_string(&take(name, inline, argv, &mut i)?),
        };
        check_enum(name, spec, &value)?;
        args.insert(prop.to_string(), value);
    }
    for name in required(&schema) {
        if args.contains_key(&name) {
            continue;
        }
        if let Some(default) = props.get(&name).and_then(|p| p.get("default")) {
            args.insert(name, default.clone());
            continue;
        }
        return Err(FlagError {
            kind: FlagErrorKind::Missing,
            message: format!("{} needs --{name}", display_name(tool)),
            flag: Some(name),
            suggest: None,
            removed: false,
        });
    }
    Ok(Bound::Call {
        arguments: Value::Object(args),
        output,
    })
}

fn unknown_flag(tool: &ExposedTool, flag: &str, previous: Previous) -> FlagError {
    let said = schema_diff::unknown_flag(flag, &tool.spec, previous);
    FlagError {
        kind: FlagErrorKind::UnknownFlag,
        message: format!("{}: {}", display_name(tool), said.message),
        flag: Some(flag.to_string()),
        suggest: said.suggest,
        removed: said.removed,
    }
}

fn bad_value(flag: &str, message: String) -> FlagError {
    FlagError {
        kind: FlagErrorKind::BadValue,
        message,
        flag: Some(flag.to_string()),
        suggest: None,
        removed: false,
    }
}

/// The value after `--name`: `--name=v`, or the next word verbatim, even
/// one that starts with `-` or looks like a number.
fn take(
    name: &str,
    inline: Option<String>,
    argv: &[String],
    i: &mut usize,
) -> Result<String, FlagError> {
    if let Some(v) = inline {
        return Ok(v);
    }
    let Some(next) = argv.get(*i) else {
        return Err(bad_value(name, format!("--{name} needs a value")));
    };
    *i += 1;
    Ok(next.clone())
}

fn coerce(name: &str, kind: &str, raw: &str) -> Result<Value, FlagError> {
    match kind {
        "string" => Ok(Value::String(raw.to_string())),
        // i64 directly: through f64, digits past 2^53 are lost.
        "integer" => raw
            .parse::<i64>()
            .map(Value::from)
            .map_err(|_| bad_value(name, format!("--{name} takes an integer, not {raw}"))),
        "number" => raw
            .parse::<f64>()
            .ok()
            .and_then(Number::from_f64)
            .map(Value::Number)
            .ok_or_else(|| bad_value(name, format!("--{name} takes a number, not {raw}"))),
        "boolean" => match raw {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => Err(bad_value(
                name,
                format!("--{name} takes true or false, not {raw}"),
            )),
        },
        _ => Ok(json_or_string(raw)),
    }
}

fn json_or_string(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

fn check_enum(name: &str, spec: &Value, value: &Value) -> Result<(), FlagError> {
    let Some(choices) = spec.get("enum").and_then(|e| e.as_array()) else {
        return Ok(());
    };
    if choices.contains(value) {
        return Ok(());
    }
    let listed: Vec<String> = choices.iter().map(choice_text).collect();
    Err(bad_value(
        name,
        format!(
            "--{name} is one of {}, not {}",
            listed.join(", "),
            choice_text(value)
        ),
    ))
}

fn choice_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// An unknown flag is refused only when the schema says what its
/// properties are and that there are no others. A schema whose top level
/// combines or refers to others may accept names `properties` does not
/// list, and the backend is the one to say no.
fn refuses_unknown(schema: &Value, props: &BTreeMap<String, Value>) -> bool {
    !props.is_empty()
        && schema.get("additionalProperties") != Some(&Value::Bool(true))
        && ["anyOf", "oneOf", "allOf", "$ref"]
            .iter()
            .all(|k| schema.get(*k).is_none())
}

fn input_schema(tool: &ExposedTool) -> Value {
    tool.spec
        .input_schema
        .clone()
        .unwrap_or_else(|| serde_json::json!({"type": "object"}))
}

fn properties(schema: &Value) -> BTreeMap<String, Value> {
    schema
        .get("properties")
        .and_then(|p| p.as_object())
        .map(|p| p.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

fn required(schema: &Value) -> Vec<String> {
    schema
        .get("required")
        .and_then(|r| r.as_array())
        .map(|r| {
            r.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// `"string"`, or `["string", "null"]` read as `"string"`. Any other union
/// is no single type.
fn scalar_type(spec: &Value) -> Option<&str> {
    match spec.get("type")? {
        Value::String(s) => Some(s),
        Value::Array(kinds) => {
            let mut named = kinds
                .iter()
                .filter_map(|k| k.as_str())
                .filter(|k| *k != "null");
            let one = named.next()?;
            named.next().is_none().then_some(one)
        }
        _ => None,
    }
}

fn flags_of(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| format!("--{n}")).collect()
}

fn display_name(tool: &ExposedTool) -> String {
    format!("{} {}", tool.server, tool.tool)
}

/// Help is the schema, not a file someone wrote. A flag is shown as
/// listed; its kebab-case form also works. A flag the last change added
/// says so.
pub fn help_text(tool: &ExposedTool, previous: Previous) -> String {
    let mut lines = vec![format!("loom call {}", display_name(tool))];
    if let Some(about) = tool.spec.description.as_deref().filter(|d| !d.is_empty()) {
        lines.push(String::new());
        lines.push(about.to_string());
    }
    let schema = input_schema(tool);
    let props = properties(&schema);
    lines.push(String::new());
    if props.is_empty() {
        lines.push("no flags".into());
        return lines.join("\n");
    }
    let required = required(&schema);
    let added = previous.map(|(old, at)| {
        (
            schema_diff::diff(old, &tool.spec).added,
            schema_diff::clock(at),
        )
    });
    for (name, spec) in &props {
        let kind = match scalar_type(spec) {
            Some("array") => format!(
                "{}, repeatable",
                scalar_type(spec.get("items").unwrap_or(&Value::Null)).unwrap_or("value")
            ),
            Some(kind) => kind.to_string(),
            None => "json".to_string(),
        };
        let need = if required.contains(name) {
            "required"
        } else {
            "optional"
        };
        let mut tail = format!("{kind}, {need}");
        if let Some((added, at)) = &added {
            if added.contains(name) {
                tail.push_str(&format!(", new since {at}"));
            }
        }
        if let Some(choices) = spec.get("enum").and_then(|e| e.as_array()) {
            let listed: Vec<String> = choices.iter().map(choice_text).collect();
            tail.push_str(&format!(", one of {}", listed.join("|")));
        }
        if let Some(about) = spec
            .get("description")
            .and_then(|d| d.as_str())
            .filter(|d| !d.is_empty())
        {
            tail.push_str(&format!(". {about}"));
        }
        lines.push(format!("  --{name:<18} {tail}"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::protocol::Tool;

    fn tool(name: &str, schema: Value) -> ExposedTool {
        ExposedTool {
            router_name: format!("github__{name}"),
            server: "github".into(),
            tool: name.into(),
            spec: Tool {
                name: name.into(),
                title: None,
                description: Some("open an issue".into()),
                input_schema: Some(schema),
                output_schema: None,
                annotations: None,
                meta: None,
            },
        }
    }

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| s.to_string()).collect()
    }

    fn call(bound: Bound) -> Value {
        match bound {
            Bound::Call { arguments, .. } => arguments,
            Bound::Help(h) => panic!("expected a call, got help: {h}"),
        }
    }

    fn issue() -> ExposedTool {
        tool(
            "create_issue",
            json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string"},
                    "limit": {"type": "integer"},
                    "labels": {"type": "array", "items": {"type": "string"}},
                    "draft": {"type": "boolean"}
                },
                "required": ["title"]
            }),
        )
    }

    /// `--x` accepts `["boolean", "null"]`. `--no-x` used to read only a
    /// string type, so the same property was a flag one way and not the other.
    #[test]
    fn no_x_is_false_for_a_nullable_boolean() {
        let tool = tool(
            "create_issue",
            json!({
                "type": "object",
                "properties": {"draft": {"type": ["boolean", "null"]}},
                "additionalProperties": false
            }),
        );
        let bound = bind(&tool, &words(&["--no-draft"]), None, None).unwrap();
        assert_eq!(call(bound)["draft"], json!(false));
    }

    #[test]
    fn a_numeric_token_stays_a_string_for_a_string_property() {
        let args = call(bind(&issue(), &words(&["--title", "0123"]), None, None).unwrap());
        assert_eq!(args["title"], json!("0123"));
        // and a string takes the next word even when it looks like a flag value
        let args = call(bind(&issue(), &words(&["--title", "-5"]), None, None).unwrap());
        assert_eq!(args["title"], json!("-5"));
    }

    #[test]
    fn a_hyphenated_tool_name_resolves() {
        let listed = ["create-issue", "list_issues", "getUser"];
        assert_eq!(
            match_name("create-issue", listed),
            Match::Found("create-issue")
        );
        assert_eq!(
            match_name("create_issue", listed),
            Match::Found("create-issue")
        );
        assert_eq!(
            match_name("list-issues", listed),
            Match::Found("list_issues")
        );
        assert_eq!(match_name("get-user", listed), Match::Found("getUser"));
        // Two listed names that fold together: the exact one wins, and a
        // third spelling is ambiguous and names both.
        let both = ["a_b", "a-b"];
        assert_eq!(match_name("a_b", both), Match::Found("a_b"));
        assert_eq!(
            match_name("A-B", both),
            Match::Ambiguous(vec!["a_b", "a-b"])
        );
    }

    #[test]
    fn a_repeated_flag_becomes_an_array() {
        let args = call(
            bind(
                &issue(),
                &words(&["--title", "t", "--labels", "bug", "--labels", "p1"]),
                None,
                None,
            )
            .unwrap(),
        );
        assert_eq!(args["labels"], json!(["bug", "p1"]));
    }

    #[test]
    fn a_large_integer_keeps_its_digits() {
        let args = call(
            bind(
                &issue(),
                &words(&["--title", "t", "--limit", "9007199254740993"]),
                None,
                None,
            )
            .unwrap(),
        );
        assert_eq!(args["limit"].to_string(), "9007199254740993");
    }

    #[test]
    fn additional_properties_true_accepts_an_unknown_flag() {
        let open = tool(
            "search",
            json!({"type": "object", "properties": {"q": {"type": "string"}}, "additionalProperties": true}),
        );
        let args =
            call(bind(&open, &words(&["--q", "x", "--page-size", "5"]), None, None).unwrap());
        assert_eq!(args["page-size"], json!(5));
        // The same flag against a closed schema is refused.
        let closed = tool(
            "search",
            json!({"type": "object", "properties": {"q": {"type": "string"}}}),
        );
        let err = bind(
            &closed,
            &words(&["--q", "x", "--page-size", "5"]),
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(err.kind, FlagErrorKind::UnknownFlag);
    }

    #[test]
    fn a_typo_gets_a_suggestion() {
        let err = bind(
            &issue(),
            &words(&["--title", "t", "--limt", "3"]),
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(err.kind, FlagErrorKind::UnknownFlag);
        assert_eq!(err.flag.as_deref(), Some("limt"));
        assert_eq!(err.suggest.as_deref(), Some("limit"));
        assert!(err.message.contains("--limit"), "{err}");
        assert!(!err.removed);
    }

    #[test]
    fn a_removed_flag_says_when_and_help_marks_the_new_one() {
        // Before the change the tool took --draft and no --labels.
        let old = tool(
            "create_issue",
            json!({"type": "object", "properties": {"title": {}, "draft": {}}}),
        )
        .spec;
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(14 * 3600 + 2 * 60);
        let mut now = issue();
        now.spec.input_schema.as_mut().unwrap()["properties"]
            .as_object_mut()
            .unwrap()
            .remove("draft");
        let err = bind(
            &now,
            &words(&["--title", "t", "--draft"]),
            None,
            Some((&old, at)),
        )
        .unwrap_err();
        assert_eq!(err.kind, FlagErrorKind::UnknownFlag);
        assert!(err.removed);
        assert_eq!(err.suggest, None);
        assert_eq!(
            err.message,
            "github create_issue: --draft was removed from the schema at 14:02 UTC"
        );

        let help = help_text(&now, Some((&old, at)));
        let line = |flag: &str| {
            help.lines()
                .find(|l| l.trim_start().starts_with(&format!("--{flag} ")))
                .unwrap()
                .to_string()
        };
        assert!(line("labels").contains("new since 14:02 UTC"), "{help}");
        assert!(line("limit").contains("new since"), "{help}");
        assert!(!line("title").contains("new since"), "{help}");
        assert!(!help_text(&now, None).contains("new since"));
    }

    #[test]
    fn a_boolean_never_takes_the_next_word() {
        let err = bind(
            &issue(),
            &words(&["--draft", "--title", "t", "yes"]),
            None,
            None,
        )
        .unwrap_err();
        assert!(err.message.contains("takes flags, not yes"), "{err}");
        let args = call(
            bind(
                &issue(),
                &words(&["--title", "t", "--no-draft"]),
                None,
                None,
            )
            .unwrap(),
        );
        assert_eq!(args["draft"], json!(false));
    }

    #[test]
    fn a_value_outside_the_enum_lists_the_choices() {
        let t = tool(
            "set",
            json!({"type": "object", "properties": {"state": {"type": "string", "enum": ["open", "closed"]}}}),
        );
        let err = bind(&t, &words(&["--state", "shut"]), None, None).unwrap_err();
        assert_eq!(err.kind, FlagErrorKind::BadValue);
        assert!(err.message.contains("open, closed"), "{err}");
    }

    #[test]
    fn help_is_loom_s_unless_the_schema_has_a_help_property() {
        assert!(matches!(
            bind(&issue(), &words(&["--help"]), None, None),
            Ok(Bound::Help(_))
        ));
        let t = tool(
            "man",
            json!({"type": "object", "properties": {"help": {"type": "string"}}}),
        );
        let args = call(bind(&t, &words(&["--help", "ls"]), None, None).unwrap());
        assert_eq!(args["help"], json!("ls"));
    }

    #[test]
    fn flags_lay_over_the_json_base() {
        let base = json!({"title": "from json", "limit": 1});
        let args = call(bind(&issue(), &words(&["--limit", "2"]), Some(&base), None).unwrap());
        assert_eq!(args, json!({"title": "from json", "limit": 2}));
    }
}
