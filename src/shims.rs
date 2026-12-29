//! Daemon-owned thin CLI shims.
//!
//! Every enabled server and tool becomes an executable wrapper in `shims/`
//! that delegates immediately to `loom call`. Zero flags or schemas are baked
//! into a shim: `loom call` checks the live schema on every invocation, so
//! upstream schema updates take effect without regenerating anything.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use serde::Serialize;

use crate::commands;
use crate::config::ShimMode;
use crate::names;
use crate::pool::ExposedTool;

pub const MANAGED_MARKER: &str = "# loom-managed-shim";

/// Common shell builtins and core binaries a bare `<server>` shim must never
/// shadow on `PATH`. Per-tool shims `<server>-<tool>` are still generated.
const RESERVED_NAMES: &[&str] = &[
    "awk", "bash", "cat", "cd", "chmod", "chown", "cp", "curl", "echo", "env", "false", "find",
    "fish", "git", "grep", "kill", "loom", "ls", "man", "mkdir", "mv", "node", "npm", "ps", "pwd",
    "python", "python3", "rm", "rmdir", "rustc", "cargo", "sed", "sh", "ssh", "su", "sudo", "test",
    "true", "which", "zsh",
];

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ShimEntry {
    pub name: String,
    /// `"server"` or `"tool"`.
    pub kind: String,
    pub server: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    pub command: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ShimsReport {
    pub dir: String,
    pub auto_shims: bool,
    pub shim_mode: ShimMode,
    pub path_export: String,
    pub shims: Vec<ShimEntry>,
}

/// Deterministic shim command name for one tool (`<server>-<kebab-tool>`).
pub fn tool_shim_name(server: &str, tool_or_alias: &str) -> String {
    format!(
        "{}-{}",
        sanitize_part(server),
        sanitize_part(&commands::kebab(tool_or_alias))
    )
}

/// Suggested CLI invocation for one tool (`loom call <server> <kebab-tool>`).
pub fn cli_command_for(server: &str, tool_or_alias: &str) -> String {
    format!("loom call {server} {}", commands::kebab(tool_or_alias))
}

/// The `loom` binary path embedded in generated shims. Uses the current
/// executable when it is named `loom`, otherwise delegates to `loom` on PATH.
pub fn resolve_loom_bin() -> String {
    if let Ok(exe) = std::env::current_exe() {
        if exe.file_name().and_then(|n| n.to_str()) == Some("loom") {
            return exe.display().to_string();
        }
    }
    "loom".to_string()
}

pub fn path_export(dir: &Path) -> String {
    format!("export PATH=\"{}:$PATH\"", dir.display())
}

/// Compute the desired set of shims without touching disk.
pub fn plan(servers: &[String], tools: &[ExposedTool], mode: ShimMode) -> Vec<ShimEntry> {
    if mode == ShimMode::Off {
        return Vec::new();
    }
    let mut entries = Vec::new();
    let mut used = BTreeSet::new();

    for server in servers {
        let name = sanitize_part(server);
        if name.is_empty() || is_reserved(&name) || !used.insert(name.clone()) {
            continue;
        }
        entries.push(ShimEntry {
            name,
            kind: "server".into(),
            server: server.clone(),
            tool: None,
            command: format!("loom call {server}"),
        });
    }

    if mode == ShimMode::All {
        for tool in tools {
            let display_tool = exposed_tool_suffix(&tool.server, &tool.router_name)
                .unwrap_or_else(|| tool.tool.clone());
            let base = tool_shim_name(&tool.server, &display_tool);
            if base.is_empty() || is_reserved(&base) {
                continue;
            }
            let mut candidate = base.clone();
            let mut suffix = 2usize;
            while !used.insert(candidate.clone()) {
                candidate = format!("{base}-{suffix}");
                suffix += 1;
            }
            entries.push(ShimEntry {
                name: candidate,
                kind: "tool".into(),
                server: tool.server.clone(),
                tool: Some(display_tool.clone()),
                command: cli_command_for(&tool.server, &display_tool),
            });
        }
    }

    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// Sync managed executable shims inside `dir`, creating/updating desired
/// wrappers and pruning stale `# loom-managed-shim` scripts while leaving
/// any non-loom files untouched.
pub fn sync(
    dir: &Path,
    loom_bin: &str,
    servers: &[String],
    tools: &[ExposedTool],
    mode: ShimMode,
) -> Result<Vec<ShimEntry>> {
    let planned = plan(servers, tools, mode);
    if mode == ShimMode::Off && !dir.exists() {
        return Ok(planned);
    }
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut desired: BTreeMap<String, String> = BTreeMap::new();
    for entry in &planned {
        let body = render_script(loom_bin, &entry.server, entry.tool.as_deref());
        desired.insert(entry.name.clone(), body);
    }

    for (name, body) in &desired {
        let path = dir.join(name);
        let unchanged = std::fs::read_to_string(&path)
            .map(|existing| existing == *body)
            .unwrap_or(false);
        if unchanged {
            continue;
        }
        // Never overwrite an unmanaged file someone placed in this directory.
        if path.exists() && !is_managed_file(&path) {
            continue;
        }
        write_executable(&path, body)?;
    }

    // Prune stale loom-managed shims no longer in `desired`.
    if let Ok(read_dir) = std::fs::read_dir(dir) {
        for item in read_dir.flatten() {
            let path = item.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if desired.contains_key(name) {
                continue;
            }
            if is_managed_file(&path) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    Ok(planned)
}

/// Remove every `# loom-managed-shim` file in `dir`, preserving all others.
pub fn clean(dir: &Path) -> Result<usize> {
    if !dir.exists() {
        return Ok(0);
    }
    let mut removed = 0usize;
    for item in std::fs::read_dir(dir)?.flatten() {
        let path = item.path();
        if path.is_file() && is_managed_file(&path) {
            std::fs::remove_file(&path)?;
            removed += 1;
        }
    }
    Ok(removed)
}

fn render_script(loom_bin: &str, server: &str, tool: Option<&str>) -> String {
    let bin = shell_quote(loom_bin);
    let server_q = shell_quote(server);
    match tool {
        Some(tool) => {
            let tool_q = shell_quote(tool);
            format!("#!/bin/sh\n{MANAGED_MARKER}\nexec {bin} call {server_q} {tool_q} \"$@\"\n")
        }
        None => format!("#!/bin/sh\n{MANAGED_MARKER}\nexec {bin} call {server_q} \"$@\"\n"),
    }
}

fn write_executable(path: &Path, content: &str) -> Result<()> {
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    std::fs::write(&tmp, content).with_context(|| format!("writing {}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

fn is_managed_file(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .map(|text| text.lines().take(3).any(|l| l.trim() == MANAGED_MARKER))
        .unwrap_or(false)
}

fn is_reserved(name: &str) -> bool {
    RESERVED_NAMES.contains(&name)
}

fn sanitize_part(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            out.push(c.to_ascii_lowercase());
        } else {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

fn exposed_tool_suffix(server: &str, router_name: &str) -> Option<String> {
    let prefix = format!("{}__", names::router_name(server, "x").split("__").next()?);
    router_name
        .strip_prefix(&prefix)
        .filter(|rest| !rest.is_empty())
        .map(str::to_string)
}

fn shell_quote(s: &str) -> String {
    let escaped = s.replace('\'', "'\\''");
    format!("'{escaped}'")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::protocol::Tool;

    fn exposed(server: &str, tool: &str) -> ExposedTool {
        ExposedTool {
            router_name: format!("{server}__{tool}"),
            server: server.into(),
            tool: tool.into(),
            origin_source: server.into(),
            spec: Tool {
                name: tool.into(),
                title: None,
                description: None,
                input_schema: Some(json!({"type": "object"})),
                output_schema: None,
                annotations: None,
                meta: None,
            },
        }
    }

    #[test]
    fn sync_writes_thin_shims_skips_reserved_and_prunes_stale() {
        let dir = std::env::temp_dir().join(format!("loom-shims-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Unmanaged user file must never be deleted or overwritten.
        let keep = dir.join("custom-tool");
        std::fs::write(&keep, "#!/bin/sh\necho user\n").unwrap();

        let servers = vec!["github".into(), "git".into()];
        let tools = vec![
            exposed("github", "create_issue"),
            exposed("git", "status_short"),
        ];
        let entries = sync(&dir, "/usr/local/bin/loom", &servers, &tools, ShimMode::All).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"github"), "{names:?}");
        assert!(!names.contains(&"git"), "reserved name shadowed: {names:?}");
        assert!(names.contains(&"github-create-issue"), "{names:?}");
        assert!(names.contains(&"git-status-short"), "{names:?}");

        let script = std::fs::read_to_string(dir.join("github-create-issue")).unwrap();
        assert!(script.contains(MANAGED_MARKER));
        assert!(script.contains("exec '/usr/local/bin/loom' call 'github' 'create_issue' \"$@\""));

        // Switching from All -> Server keeps only `<server>` shims and prunes stale tool shims.
        let srv_only = sync(
            &dir,
            "/usr/local/bin/loom",
            &servers,
            &tools,
            ShimMode::Server,
        )
        .unwrap();
        let srv_names: Vec<&str> = srv_only.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(srv_names, vec!["github"]);
        assert!(dir.join("github").exists());
        assert!(!dir.join("github-create-issue").exists());
        assert!(!dir.join("git-status-short").exists());
        assert!(keep.exists());

        // Switching to Off prunes all remaining managed shims while keeping unmanaged user files.
        let off = sync(&dir, "/usr/local/bin/loom", &servers, &tools, ShimMode::Off).unwrap();
        assert!(off.is_empty());
        assert!(!dir.join("github").exists());
        assert!(keep.exists());

        // Re-sync Server mode then test clean().
        let entries2 = sync(
            &dir,
            "/usr/local/bin/loom",
            &["github".into()],
            &tools,
            ShimMode::Server,
        )
        .unwrap();
        assert_eq!(entries2.len(), 1);
        let removed = clean(&dir).unwrap();
        assert_eq!(removed, 1);
        assert!(keep.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
