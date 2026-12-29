//! Each server's last tool list, on disk.
//!
//! `schemas/<server>.json` next to `loom.db`. A restarted daemon reads it,
//! so `tools/list` answers without starting any server; the first call to
//! that server lists again before it is sent. A file written for another
//! command or URL is ignored: the server behind the name changed.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use anyhow::Result;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use crate::backend::ListedTools;
use crate::config::Config;
use crate::config::ServerConfig;
use crate::protocol::Tool;

#[derive(Serialize, Deserialize)]
struct File {
    server: String,
    /// Which backend produced the list: a hash of transport, command,
    /// args, manifestArgs, callArgs, cwd and url. Env and headers are left
    /// out, because a token refresh rewrites them without changing the server.
    backend: String,
    tools: Vec<Tool>,
    /// The list before the last change, so it survives a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous: Option<Vec<Tool>>,
    /// When loom saw that change, in Unix seconds.
    #[serde(rename = "changedAt", default, skip_serializing_if = "Option::is_none")]
    changed_at: Option<u64>,
}

/// What the pool keeps across a restart.
pub struct Saved {
    pub tools: ListedTools,
    pub previous: Option<ListedTools>,
    pub changed_at: Option<SystemTime>,
}

pub fn path(dir: &Path, server: &str) -> PathBuf {
    dir.join(format!("{server}.json"))
}

pub fn load(dir: &Path, cfg: &ServerConfig) -> Option<Saved> {
    let text = std::fs::read_to_string(path(dir, &cfg.name)).ok()?;
    let file: File = match serde_json::from_str(&text) {
        Ok(file) => file,
        Err(e) => {
            tracing::warn!(server = %cfg.name, "ignoring the saved tool list: {e}");
            return None;
        }
    };
    if file.server != cfg.name || file.backend != backend_of(cfg) {
        return None;
    }
    Some(Saved {
        tools: ListedTools::from_tools(file.tools),
        previous: file.previous.map(ListedTools::from_tools),
        changed_at: file
            .changed_at
            .map(|secs| UNIX_EPOCH + Duration::from_secs(secs)),
    })
}

pub fn save(dir: &Path, cfg: &ServerConfig, saved: &Saved) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let file = File {
        server: cfg.name.clone(),
        backend: backend_of(cfg),
        tools: saved.tools.tools.clone(),
        previous: saved.previous.as_ref().map(|p| p.tools.clone()),
        changed_at: saved
            .changed_at
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs()),
    };
    let target = path(dir, &cfg.name);
    let tmp = target.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&file)? + "\n")
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &target).with_context(|| format!("replacing {}", target.display()))?;
    Ok(())
}

pub fn remove(dir: &Path, server: &str) {
    match std::fs::remove_file(path(dir, server)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            tracing::warn!(%server, "could not delete the saved tool list: {e}");
        }
        _ => {}
    }
}

/// Delete the lists of servers `cfg` no longer names. A disabled server is
/// still named, so its list stays for when it is enabled again.
pub fn sweep(dir: &Path, cfg: &Config) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file = entry.path();
        if file.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(server) = file.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if cfg.server(server).is_none() {
            remove(dir, server);
        }
    }
}

fn backend_of(cfg: &ServerConfig) -> String {
    let identity = serde_json::json!({
        "transport": cfg.resolved_transport(),
        "command": cfg.command,
        "args": cfg.args,
        "manifestArgs": cfg.manifest_args,
        "callArgs": cfg.call_args,
        "cwd": cfg.cwd,
        "url": cfg.url,
    });
    Sha256::digest(identity.to_string().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Transport;

    #[test]
    fn changing_manifest_or_call_args_invalidates_saved_schema() {
        let dir = std::env::temp_dir().join(format!("loom-saved-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = ServerConfig {
            name: "ops".into(),
            enabled: true,
            transport: Transport::Cli,
            command: Some("ops-cli".into()),
            args: Vec::new(),
            manifest_args: vec!["--manifest-v1".into()],
            call_args: vec!["call".into()],
            env: Default::default(),
            cwd: None,
            url: None,
            headers: Default::default(),
            about: None,
            merge_into: None,
            merge_override: false,
        };
        let saved = Saved {
            tools: ListedTools::from_tools(vec![Tool {
                name: "ping".into(),
                title: None,
                description: None,
                input_schema: None,
                output_schema: None,
                annotations: None,
                meta: None,
            }]),
            previous: None,
            changed_at: None,
        };
        save(&dir, &cfg, &saved).unwrap();
        assert!(load(&dir, &cfg).is_some());

        cfg.manifest_args = vec!["--manifest-v2".into()];
        assert!(load(&dir, &cfg).is_none());

        cfg.manifest_args = vec!["--manifest-v1".into()];
        assert!(load(&dir, &cfg).is_some());

        cfg.call_args = vec!["exec".into()];
        assert!(load(&dir, &cfg).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
