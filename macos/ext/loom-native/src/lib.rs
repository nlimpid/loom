//! The one thing the window cannot do itself.
//!
//! A packaged app's script is sandboxed: `process.spawn` refuses every
//! command, including the daemon the app shipped. This crate is native code
//! in the same process, so it runs with the app's own permissions. It starts
//! the bundled `loom` binary and leaves a `loom` command where a terminal
//! looks.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use nsh_core::prelude::*;

/// Starts the daemon the app shipped, and the command that talks to it.
#[module]
pub struct Daemon;

#[module]
impl Daemon {
    /// Copies the bundled binary to `~/.local/bin/loom`, marks it executable,
    /// and starts `loom serve`. The caller has already probed the port: a
    /// daemon that answered, including with 401, is not started again, and
    /// this is not called. Returns the path of the command, or the reason
    /// it could not start.
    pub fn start(hint: String) -> Result<String, String> {
        let bundled = find_bundled(&hint)?;
        let home = std::env::var("HOME").map_err(|_| "no home directory".to_string())?;
        let dest = PathBuf::from(&home).join(".local/bin/loom");
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::copy(&bundled, &dest).map_err(|e| format!("copying the daemon: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&dest).map_err(|e| e.to_string())?.permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&dest, perms).map_err(|e| e.to_string())?;
        }
        let mut child = Command::new(&dest);
        child
            .arg("serve")
            .arg("--addr")
            .arg("127.0.0.1:3427") // the window's DEFAULT_PORT; it reads the bound address back from the state directory
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        child.spawn().map_err(|e| format!("starting the daemon: {e}"))?;
        Ok(dest.display().to_string())
    }
}

/// The daemon is shipped at `Contents/Resources/nsh/assets/bin/loom`. The
/// window cannot see that path, so this looks next to the running app and
/// falls back to the hint the script passed.
fn find_bundled(hint: &str) -> Result<PathBuf, String> {
    let mut tried = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(macos) = exe.parent() {
            let candidate = macos
                .parent()
                .unwrap_or(macos)
                .join("Resources/nsh/assets/bin/loom");
            if candidate.is_file() {
                return Ok(candidate);
            }
            tried.push(candidate.display().to_string());
        }
    }
    let hinted = PathBuf::from(hint);
    if hinted.is_file() {
        return Ok(hinted);
    }
    tried.push(hint.to_string());
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|e| e.to_string());
    Err(format!("exe {exe}; tried {}", tried.join(", ")))
}

#[native_module("loom-native")]
fn native(registry: &mut Registry) {
    registry.module::<Daemon>();
}
