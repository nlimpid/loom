//! What changed in a tool's schema, and how to say so when a call names
//! an argument the schema does not have.
//!
//! `diff` compares the top-level properties of two `inputSchema`s.
//! `unknown_flag` words a refusal: an argument that was in the list before
//! the last change was removed at that time; one close to a current
//! argument gets "did you mean"; anything else gets the list.
//!
//! `POST /api/call` passes the tool from `Pool::previous()` and its change
//! time; `help_text` marks what `diff` reports as added; the pool's
//! rejected-call note carries `diff` as `_meta["loom/schema"]`.

use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use serde::Serialize;
use serde_json::Map;
use serde_json::Value;

use crate::commands;
use crate::protocol::Tool;

/// Top-level property names, each list sorted.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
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
        names
            .into_iter()
            .filter(|n| !other.contains_key(*n))
            .cloned()
            .collect()
    };
    let mut d = SchemaDiff {
        added: missing_from(new_props.keys().collect(), &old_props),
        removed: missing_from(old_props.keys().collect(), &new_props),
        required_added: new_req
            .iter()
            .filter(|n| !old_req.contains(n))
            .cloned()
            .collect(),
        required_removed: old_req
            .iter()
            .filter(|n| !new_req.contains(n))
            .cloned()
            .collect(),
        retyped: old_props
            .iter()
            .filter(|(n, p)| {
                new_props
                    .get(*n)
                    .is_some_and(|q| p.get("type") != q.get("type"))
            })
            .map(|(n, _)| n.clone())
            .collect(),
    };
    for list in [
        &mut d.added,
        &mut d.removed,
        &mut d.required_added,
        &mut d.required_removed,
        &mut d.retyped,
    ] {
        list.sort();
    }
    d
}

/// The refusal for an argument `current` does not have: the 422's
/// `error`, `suggest` and `removed`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnknownFlag {
    pub message: String,
    /// The current property a typo was probably meant to be, as listed.
    pub suggest: Option<String>,
    pub removed: bool,
}

/// `flag` is the name as typed, with or without `--`. `previous` is the
/// same tool in the list before the last change, and when that change was.
/// Names compare in kebab case and are shown as listed, as `bind` does.
pub fn unknown_flag(
    flag: &str,
    current: &Tool,
    previous: Option<(&Tool, SystemTime)>,
) -> UnknownFlag {
    let typed = flag.trim_start_matches('-');
    let props = properties(current);

    if let Some((old, at)) = previous {
        let folded = commands::kebab(typed);
        if let Some(gone) = properties(old)
            .keys()
            .find(|p| commands::kebab(p) == folded && !props.contains_key(*p))
        {
            return UnknownFlag {
                message: format!("--{gone} was removed from the schema at {}", clock(at)),
                suggest: None,
                removed: true,
            };
        }
    }

    if let Some(p) = commands::suggest(typed, props.keys().map(String::as_str)) {
        return UnknownFlag {
            message: format!("--{typed} is not a flag; did you mean --{p}"),
            suggest: Some(p.to_string()),
            removed: false,
        };
    }

    let message = if props.is_empty() {
        format!("--{typed} is not a flag; {} takes none", current.name)
    } else {
        let all: Vec<String> = props.keys().map(|p| format!("--{p}")).collect();
        format!("--{typed} is not a flag; the flags are {}", all.join(", "))
    };
    UnknownFlag {
        message,
        suggest: None,
        removed: false,
    }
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
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// `HH:MM UTC`. The daemon's clock and the caller's may not share a zone,
/// so the zone is said.
pub fn clock(at: SystemTime) -> String {
    let secs = at
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        % 86_400;
    format!("{:02}:{:02} UTC", secs / 3600, secs % 3600 / 60)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;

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
        assert_eq!(
            diff(&bare, &new).added,
            ["cursor", "page", "perPage", "query", "sort"]
        );
    }

    #[test]
    fn removed_is_said_before_a_near_match() {
        // `--limit` is one edit from `limits`, which is current, but it was
        // in the list before the change, so that is what the caller hears.
        let old = tool(json!({"properties": {"limit": {}, "query": {}}}));
        let new = tool(json!({"properties": {"limits": {}, "query": {}}}));
        let at = UNIX_EPOCH + Duration::from_secs(3 * 86_400 + 14 * 3600 + 2 * 60 + 59);
        let got = unknown_flag("--limit", &new, Some((&old, at)));
        assert_eq!(
            got.message,
            "--limit was removed from the schema at 14:02 UTC"
        );
        assert!(got.removed);
        assert_eq!(got.suggest, None);
        // Without the previous list, it is a near match.
        let got = unknown_flag("--limit", &new, None);
        assert!(!got.removed);
        assert_eq!(got.suggest.as_deref(), Some("limits"));
    }

    #[test]
    fn removed_matches_across_spellings_and_says_the_flag_as_listed() {
        let old = tool(json!({"properties": {"maxResults": {}}}));
        let new = tool(json!({"properties": {"query": {}}}));
        let got = unknown_flag("max-results", &new, Some((&old, UNIX_EPOCH)));
        assert_eq!(
            got.message,
            "--maxResults was removed from the schema at 00:00 UTC"
        );
    }

    #[test]
    fn a_flag_that_was_never_there_and_is_not_close_gets_the_list() {
        let old = tool(json!({"properties": {"query": {}}}));
        let new = tool(json!({"properties": {"query": {}, "per_page": {}}}));
        let got = unknown_flag("--verbose", &new, Some((&old, UNIX_EPOCH)));
        assert_eq!(
            got,
            UnknownFlag {
                message: "--verbose is not a flag; the flags are --per_page, --query".into(),
                suggest: None,
                removed: false
            }
        );
        // Two edits is too far for a four-letter flag, one is not.
        assert_eq!(
            unknown_flag("--qury", &new, None).suggest.as_deref(),
            Some("query")
        );
        assert_eq!(unknown_flag("--qr", &new, None).suggest, None);
        assert_eq!(
            unknown_flag("--x", &tool(json!({})), None).message,
            "--x is not a flag; search takes none"
        );
    }
}
