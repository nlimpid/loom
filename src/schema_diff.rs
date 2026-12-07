//! What changed in a tool's schema, and how to say so when a call names
//! an argument the schema does not have.
//!
//! `diff` compares the top-level properties of two `inputSchema`s.
//! `unknown_flag` words a refusal: an argument that was in the list before
//! the last change was removed at that time; one close to a current
//! argument gets "did you mean"; anything else gets the list.
//!
//! SEAM (step 6 ↔ steps 3 and 4). Nothing calls this yet. When they land:
//! - The pool's `previous` list and `changed_at` (step 3) are the
//!   `previous` argument: the tool of the same name in `previous`, and
//!   `changed_at`.
//! - `bind`'s unknown-flag refusal (step 4), in the CLI command path,
//!   builds its flag error from `unknown_flag` and uses `.message`,
//!   `.suggest` and `.removed` directly. The flag it names stays the flag
//!   as the caller typed it.
//! - `help_text` (step 4) marks a flag when `diff(previous, current).added`
//!   holds its property.
//! - `same_name` and `flag` stand in for bind's kebab-case rule; use bind's
//!   when it exists.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Map, Value};

use crate::protocol::Tool;

/// Top-level property names, each list sorted.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SchemaDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub required_added: Vec<String>,
    pub required_removed: Vec<String>,
    /// In both, with a different `type`.
    pub retyped: Vec<String>,
}

impl SchemaDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.required_added.is_empty()
            && self.required_removed.is_empty()
            && self.retyped.is_empty()
    }
}

pub fn diff(old: &Tool, new: &Tool) -> SchemaDiff {
    let (old_props, new_props) = (properties(old), properties(new));
    let (old_req, new_req) = (required(old), required(new));
    let missing_from = |names: Vec<&String>, other: &Map<String, Value>| -> Vec<String> {
        names.into_iter().filter(|n| !other.contains_key(*n)).cloned().collect()
    };
    let mut d = SchemaDiff {
        added: missing_from(new_props.keys().collect(), &old_props),
        removed: missing_from(old_props.keys().collect(), &new_props),
        required_added: new_req.iter().filter(|n| !old_req.contains(n)).cloned().collect(),
        required_removed: old_req.iter().filter(|n| !new_req.contains(n)).cloned().collect(),
        retyped: old_props
            .iter()
            .filter(|(n, p)| new_props.get(*n).is_some_and(|q| p.get("type") != q.get("type")))
            .map(|(n, _)| n.clone())
            .collect(),
    };
    for list in [&mut d.added, &mut d.removed, &mut d.required_added, &mut d.required_removed, &mut d.retyped] {
        list.sort();
    }
    d
}

/// The refusal for an argument `current` does not have. The CLI's flag
/// error uses these fields as they are.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnknownFlag {
    pub message: String,
    /// The current property's flag, as `--name`.
    pub suggest: Option<String>,
    pub removed: bool,
}

/// `flag` is the name as typed, with or without `--`. `previous` is the
/// same tool in the list before the last change, and when that change was.
pub fn unknown_flag(flag: &str, current: &Tool, previous: Option<(&Tool, SystemTime)>) -> UnknownFlag {
    let typed = flag.trim_start_matches('-');
    let props = properties(current);

    if let Some((old, at)) = previous {
        if let Some(gone) = properties(old).keys().find(|p| same_name(p, typed) && !props.contains_key(*p)) {
            return UnknownFlag {
                message: format!("{} was removed from the schema at {}", self::flag(gone), clock(at)),
                suggest: None,
                removed: true,
            };
        }
    }

    let wanted = normalize(typed);
    let near = props
        .keys()
        .map(|p| (distance(&wanted, &normalize(p)), p))
        .filter(|(d, _)| *d <= (wanted.chars().count() / 3).max(1))
        .min();
    if let Some((_, p)) = near {
        let suggest = self::flag(p);
        return UnknownFlag { message: format!("--{typed} is not a flag; did you mean {suggest}"), suggest: Some(suggest), removed: false };
    }

    let message = if props.is_empty() {
        format!("--{typed} is not a flag; {} takes none", current.name)
    } else {
        let all: Vec<String> = props.keys().map(|p| self::flag(p)).collect();
        format!("--{typed} is not a flag; the flags are {}", all.join(", "))
    };
    UnknownFlag { message, suggest: None, removed: false }
}

fn properties(tool: &Tool) -> Map<String, Value> {
    tool.input_schema
        .as_ref()
        .and_then(|s| s.get("properties"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn required(tool: &Tool) -> Vec<String> {
    tool.input_schema
        .as_ref()
        .and_then(|s| s.get("required"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

/// `maxResults`, `max_results` and `max-results` are one name.
fn normalize(name: &str) -> String {
    name.chars().filter(|c| *c != '-' && *c != '_').flat_map(char::to_lowercase).collect()
}

fn same_name(property: &str, typed: &str) -> bool {
    normalize(property) == normalize(typed)
}

/// `maxResults` and `max_results` are both `--max-results`.
fn flag(property: &str) -> String {
    let mut out = String::from("--");
    let mut prev_lower = false;
    for c in property.chars() {
        if c == '_' {
            out.push('-');
        } else if c.is_uppercase() && prev_lower {
            out.push('-');
            out.extend(c.to_lowercase());
        } else {
            out.extend(c.to_lowercase());
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
    }
    out
}

/// Levenshtein over chars.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diag = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let next = (row[j + 1] + 1).min(row[j] + 1).min(diag + usize::from(ca != *cb));
            diag = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[b.len()]
}

/// `HH:MM UTC`. The daemon's clock and the caller's may not share a zone,
/// so the zone is said.
fn clock(at: SystemTime) -> String {
    let secs = at.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) % 86_400;
    format!("{:02}:{:02} UTC", secs / 3600, secs % 3600 / 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn tool(schema: Value) -> Tool {
        serde_json::from_value(json!({ "name": "search", "inputSchema": schema })).unwrap()
    }

    #[test]
    fn diff_reports_each_kind_of_change() {
        let old = tool(json!({
            "type": "object",
            "properties": { "query": {"type": "string"}, "limit": {"type": "integer"}, "page": {"type": "integer"}, "sort": {"type": "string"} },
            "required": ["query", "page"]
        }));
        let new = tool(json!({
            "type": "object",
            "properties": { "query": {"type": "string"}, "page": {"type": "string"}, "sort": {"type": "string"}, "perPage": {"type": "integer"}, "cursor": {"type": "string"} },
            "required": ["query", "sort", "perPage"]
        }));
        assert_eq!(
            diff(&old, &new),
            SchemaDiff {
                added: vec!["cursor".into(), "perPage".into()],
                removed: vec!["limit".into()],
                required_added: vec!["perPage".into(), "sort".into()],
                required_removed: vec!["page".into()],
                retyped: vec!["page".into()],
            }
        );
        assert!(diff(&new, &new).is_empty());
        // A tool listed without an inputSchema has no properties.
        let bare: Tool = serde_json::from_value(json!({"name": "search"})).unwrap();
        assert_eq!(diff(&bare, &new).added, ["cursor", "page", "perPage", "query", "sort"]);
    }

    #[test]
    fn removed_is_said_before_a_near_match() {
        // `--limit` is one edit from `limits`, which is current, but it was
        // in the list before the change, so that is what the caller hears.
        let old = tool(json!({"properties": {"limit": {}, "query": {}}}));
        let new = tool(json!({"properties": {"limits": {}, "query": {}}}));
        let at = UNIX_EPOCH + Duration::from_secs(3 * 86_400 + 14 * 3600 + 2 * 60 + 59);
        let got = unknown_flag("--limit", &new, Some((&old, at)));
        assert_eq!(got.message, "--limit was removed from the schema at 14:02 UTC");
        assert!(got.removed);
        assert_eq!(got.suggest, None);
        // Without the previous list, it is a near match.
        let got = unknown_flag("--limit", &new, None);
        assert!(!got.removed);
        assert_eq!(got.suggest.as_deref(), Some("--limits"));
    }

    #[test]
    fn removed_matches_across_spellings_and_says_the_flag() {
        let old = tool(json!({"properties": {"maxResults": {}}}));
        let new = tool(json!({"properties": {"query": {}}}));
        let got = unknown_flag("max-results", &new, Some((&old, UNIX_EPOCH)));
        assert_eq!(got.message, "--max-results was removed from the schema at 00:00 UTC");
    }

    #[test]
    fn a_flag_that_was_never_there_and_is_not_close_gets_the_list() {
        let old = tool(json!({"properties": {"query": {}}}));
        let new = tool(json!({"properties": {"query": {}, "per_page": {}}}));
        let got = unknown_flag("--verbose", &new, Some((&old, UNIX_EPOCH)));
        assert_eq!(got, UnknownFlag { message: "--verbose is not a flag; the flags are --per-page, --query".into(), suggest: None, removed: false });
        // Two edits is too far for a four-letter flag, one is not.
        assert_eq!(unknown_flag("--qury", &new, None).suggest.as_deref(), Some("--query"));
        assert_eq!(unknown_flag("--qr", &new, None).suggest, None);
        assert_eq!(unknown_flag("--x", &tool(json!({})), None).message, "--x is not a flag; search takes none");
    }
}
