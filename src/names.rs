//! Router tool names.
//!
//! A client sees one server. Each backend tool is named
//! `<server>__<tool>`, with characters outside `[A-Za-z0-9_-]` replaced by
//! `-`, each part cut at 64 characters. Two tools that would share a name
//! get `_2`, `_3`. This is the same rule magpie's hub uses (`cutName`,
//! `hubSep` in `internal/gateway/hub_mcp.go`), so a client that already
//! speaks to magpie's router can speak to loom without a new naming scheme.

pub const SEP: &str = "__";
const MAX: usize = 64;

pub fn router_name(server: &str, tool: &str) -> String {
    let server = sanitize(server);
    let tool = sanitize(tool);
    let mut name = format!("{server}{SEP}{tool}");
    if name.chars().count() > MAX {
        name = name.chars().take(MAX).collect();
    }
    name
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Disambiguate names that collide after sanitizing. Stable: the first
/// occurrence keeps the plain name.
pub fn uniquify(names: &mut [String]) {
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for name in names.iter_mut() {
        let n = seen.entry(name.clone()).or_insert(0);
        *n += 1;
        if *n > 1 {
            let suffix = format!("_{n}");
            let room = MAX.saturating_sub(suffix.chars().count());
            let stem: String = name.chars().take(room).collect();
            *name = format!("{stem}{suffix}");
        }
    }
}

/// Split a router name back into `(server, tool)` when `server` is a known
/// backend name. Longest server name wins, so `a__b__tool` with servers
/// `a` and `a__b` belongs to `a__b`.
pub fn split<'a>(router: &str, servers: &'a [&str]) -> Option<(&'a str, String)> {
    let mut best: Option<&str> = None;
    for s in servers {
        let prefix = format!("{}{SEP}", sanitize(s));
        if router.starts_with(&prefix) && best.map(|b| s.len() > b.len()).unwrap_or(true) {
            best = Some(s);
        }
    }
    let server = best?;
    let prefix = format!("{}{SEP}", sanitize(server));
    let tool = router[prefix.len()..].to_string();
    if tool.is_empty() {
        return None;
    }
    Some((server, tool))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let name = router_name("github", "create_issue");
        assert_eq!(name, "github__create_issue");
        let servers = ["github", "linear"];
        let refs: Vec<&str> = servers.to_vec();
        let (s, t) = split(&name, &refs).unwrap();
        assert_eq!(s, "github");
        assert_eq!(t, "create_issue");
    }

    #[test]
    fn longest_server_wins() {
        let name = router_name("a-b", "tool");
        let servers = ["a", "a-b"];
        let refs: Vec<&str> = servers.to_vec();
        let (s, t) = split(&name, &refs).unwrap();
        assert_eq!((s, t.as_str()), ("a-b", "tool"));
    }

    #[test]
    fn collision_gets_a_suffix() {
        let mut names = vec!["x__y".into(), "x__y".into()];
        uniquify(&mut names);
        assert_eq!(names[0], "x__y");
        assert_eq!(names[1], "x__y_2");
    }
}
