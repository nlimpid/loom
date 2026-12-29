//! The things the sandboxed window script cannot do itself.
//!
//! A packaged app's script is sandboxed: `process.spawn` refuses every
//! command, `process.env` hides `LOOM_HOME`/`XDG_CONFIG_HOME`, and
//! `fs/promises` refuses paths outside the app's data directory. This crate is
//! native code in the same process, so it runs with the app's own permissions:
//! it reads the daemon's bound address and bearer token from Loom's state
//! directory, starts the bundled `loom` binary, and places `loom` in
//! `~/.local/bin/loom`.

use std::env;
use std::fs;
use std::fs::File;
use std::io;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::process;
use std::process::Child;
use std::process::ChildStdin;
use std::process::Command;
use std::process::Stdio;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use nsh_core::prelude::*;

const DAEMON_ADDR: &str = "127.0.0.1:3427";
const EOF_GRACE_PERIOD: Duration = Duration::from_millis(1000);
const COMPARE_BUF_LEN: usize = 64 * 1024;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
static MANAGED_DAEMON: Mutex<Option<ManagedDaemon>> = Mutex::new(None);

struct ManagedDaemon {
    child: Child,
    stdin: Option<ChildStdin>,
}

/// Starts the daemon the app shipped and reads its state directory files.
#[module]
pub struct Daemon;

#[module]
impl Daemon {
    /// Returns the URL the running daemon bound (`http://<host>:<port>`), read
    /// from `<state_dir>/listen`. Uses `LOOM_HOME`, then `$XDG_CONFIG_HOME/loom`,
    /// then `$HOME/.config/loom`, matching the Rust daemon.
    pub fn bound_address() -> Option<String> {
        let dir = state_dir()?;
        let text = fs::read_to_string(dir.join("listen")).ok()?;
        let addr = text.trim();
        if addr.is_empty() {
            return None;
        }
        if addr.starts_with("http://") || addr.starts_with("https://") {
            Some(addr.to_string())
        } else {
            Some(format!("http://{addr}"))
        }
    }

    /// Returns the daemon's bearer token from `<state_dir>/token`, if present.
    pub fn token() -> Option<String> {
        let dir = state_dir()?;
        let text = fs::read_to_string(dir.join("token")).ok()?;
        let tok = text.trim();
        (!tok.is_empty()).then(|| tok.to_string())
    }

    /// Installs the bundled binary to `~/.local/bin/loom` (skipping the copy
    /// when already identical and executable) and starts `loom serve` owned by
    /// this app process via a piped stdin handle. When the app quits, crashes,
    /// or is killed, closing the pipe causes `loom serve` to exit cleanly.
    /// Returns the path of the command, or the reason it could not start.
    pub fn start(hint: String) -> Result<String, String> {
        let dest = prepare_daemon_binary(&hint)?;
        let mut slot = MANAGED_DAEMON.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = slot.take() {
            stop_managed(prev);
        }
        let managed = spawn_managed(&dest, &["serve", "--addr", DAEMON_ADDR])?;
        *slot = Some(managed);
        Ok(dest.display().to_string())
    }

    /// Stops the daemon started by this app process, if any, by closing its
    /// stdin pipe and reaping the child cleanly.
    pub fn stop() -> Result<(), String> {
        let mut slot = MANAGED_DAEMON.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(daemon) = slot.take() {
            stop_managed(daemon);
        }
        Ok(())
    }

    /// Stops any daemon started by this app process and starts a fresh bundled
    /// instance. Verifies the bundled binary is available before stopping the
    /// running child. Returns the path of the command, or the reason it could
    /// not restart.
    pub fn restart(hint: String) -> Result<String, String> {
        Self::start(hint)
    }
}

fn prepare_daemon_binary(hint: &str) -> Result<PathBuf, String> {
    let bundled = find_bundled(hint)?;
    let home = env::var("HOME").map_err(|_| "no home directory".to_string())?;
    let dest = PathBuf::from(&home).join(".local/bin/loom");
    install_binary(&bundled, &dest)?;
    Ok(dest)
}

fn spawn_managed(program: &Path, args: &[&str]) -> Result<ManagedDaemon, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env("LOOM_MANAGED_BY_APP", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("starting the daemon: {e}"))?;
    let stdin = child.stdin.take();
    Ok(ManagedDaemon { child, stdin })
}

fn stop_managed(mut daemon: ManagedDaemon) {
    // Closing stdin delivers EOF to `loom serve`, triggering a clean shutdown.
    drop(daemon.stdin.take());
    let deadline = Instant::now() + EOF_GRACE_PERIOD;
    loop {
        match daemon.child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            _ => break,
        }
    }
    let _ = daemon.child.kill();
    let _ = daemon.child.wait();
}

/// Installs `src` at `dst` on a fresh inode via a sibling temporary file and
/// atomic rename, skipping the copy when `dst` already has `0o755` permissions
/// and identical bytes.
///
/// Overwriting a Mach-O executable in place reuses its inode and invalidates
/// macOS's cached AMFI code signature on Apple Silicon, causing the kernel to
/// `SIGKILL` the spawned process.
fn install_binary(src: &Path, dst: &Path) -> Result<(), String> {
    if has_executable_mode(dst) && files_identical(src, dst).unwrap_or(false) {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dst.with_file_name(format!(".loom.tmp.{}.{seq}", process::id()));
    let _ = fs::remove_file(&tmp);
    let result = (|| {
        fs::copy(src, &tmp).map_err(|e| format!("copying the daemon: {e}"))?;
        #[cfg(unix)]
        {
            let mut perms = fs::metadata(&tmp).map_err(|e| e.to_string())?.permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&tmp, perms).map_err(|e| e.to_string())?;
        }
        fs::rename(&tmp, dst).map_err(|e| format!("installing the daemon: {e}"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn has_executable_mode(path: &Path) -> bool {
    #[cfg(unix)]
    {
        fs::metadata(path)
            .map(|m| m.is_file() && (m.permissions().mode() & 0o777) == 0o755)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn files_identical(src: &Path, dst: &Path) -> io::Result<bool> {
    let src_meta = fs::metadata(src)?;
    let dst_meta = fs::metadata(dst)?;
    if !src_meta.is_file() || !dst_meta.is_file() || src_meta.len() != dst_meta.len() {
        return Ok(false);
    }
    let mut src_file = File::open(src)?;
    let mut dst_file = File::open(dst)?;
    let mut src_buf = vec![0u8; COMPARE_BUF_LEN];
    let mut dst_buf = vec![0u8; COMPARE_BUF_LEN];
    loop {
        let n1 = read_chunk(&mut src_file, &mut src_buf)?;
        let n2 = read_chunk(&mut dst_file, &mut dst_buf)?;
        if n1 != n2 || src_buf[..n1] != dst_buf[..n2] {
            return Ok(false);
        }
        if n1 == 0 {
            return Ok(true);
        }
    }
}

fn read_chunk(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Loom's state directory, matching `src/config.rs`:
/// `LOOM_HOME`, then `$XDG_CONFIG_HOME/loom`, then `$HOME/.config/loom`.
fn state_dir() -> Option<PathBuf> {
    if let Some(home) = env::var_os("LOOM_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(home));
    }
    if let Some(config) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(config).join("loom"));
    }
    let home = env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".config").join("loom"))
}

/// The daemon is shipped at `Contents/Resources/nsh/assets/bin/loom`. The
/// window cannot see that path, so this looks next to the running app and
/// falls back to the hint the script passed.
fn find_bundled(hint: &str) -> Result<PathBuf, String> {
    let mut tried = Vec::new();
    if let Ok(exe) = env::current_exe() {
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
    let exe = env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|e| e.to_string());
    Err(format!("exe {exe}; tried {}", tried.join(", ")))
}

#[native_module("loom-native")]
fn native(registry: &mut Registry) {
    registry.module::<Daemon>();
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(unix)]
    use std::path::Path;
    use std::path::PathBuf;
    use std::process;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    use crate::files_identical;
    use crate::install_binary;
    #[cfg(unix)]
    use crate::spawn_managed;
    #[cfg(unix)]
    use crate::stop_managed;
    use crate::Daemon;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_test_dir(label: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("loom-native-{label}-{}-{seq}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn install_binary_replaces_existing_with_fresh_inode() {
        let dir = temp_test_dir("replace");
        let src = dir.join("bundled");
        let dst = dir.join("bin").join("loom");
        fs::write(&src, b"new-binary").unwrap();
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::write(&dst, b"old-binary").unwrap();

        #[cfg(unix)]
        let old_ino = fs::metadata(&dst).unwrap().ino();

        install_binary(&src, &dst).unwrap();

        assert_eq!(fs::read(&dst).unwrap(), b"new-binary");
        #[cfg(unix)]
        {
            let meta = fs::metadata(&dst).unwrap();
            assert_ne!(meta.ino(), old_ino);
            assert_eq!(meta.permissions().mode() & 0o777, 0o755);
        }

        let entries: Vec<_> = fs::read_dir(dst.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec!["loom"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_binary_skips_copy_when_identical_and_executable() {
        let dir = temp_test_dir("skip");
        let src = dir.join("bundled");
        let dst = dir.join("bin").join("loom");
        fs::write(&src, b"same-binary-bytes").unwrap();

        install_binary(&src, &dst).unwrap();
        #[cfg(unix)]
        let first_ino = fs::metadata(&dst).unwrap().ino();

        install_binary(&src, &dst).unwrap();
        #[cfg(unix)]
        {
            let meta = fs::metadata(&dst).unwrap();
            assert_eq!(meta.ino(), first_ino);
            assert_eq!(meta.permissions().mode() & 0o777, 0o755);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn install_binary_replaces_when_permissions_differ() {
        let dir = temp_test_dir("perms");
        let src = dir.join("bundled");
        let dst = dir.join("bin").join("loom");
        fs::write(&src, b"same-bytes").unwrap();
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::write(&dst, b"same-bytes").unwrap();
        let mut perms = fs::metadata(&dst).unwrap().permissions();
        perms.set_mode(0o644);
        fs::set_permissions(&dst, perms).unwrap();
        let old_ino = fs::metadata(&dst).unwrap().ino();

        install_binary(&src, &dst).unwrap();

        let meta = fs::metadata(&dst).unwrap();
        assert_ne!(meta.ino(), old_ino);
        assert_eq!(meta.permissions().mode() & 0o777, 0o755);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_binary_cleans_up_temp_on_failure() {
        let dir = temp_test_dir("err");
        let dst = dir.join("bin").join("loom");

        let err = install_binary(&dir.join("missing"), &dst).unwrap_err();
        assert!(
            err.contains("copying the daemon"),
            "unexpected error: {err}"
        );

        let entries: Vec<_> = fs::read_dir(dst.parent().unwrap()).unwrap().collect();
        assert!(entries.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn files_identical_compares_multi_chunk_contents() {
        let dir = temp_test_dir("cmp");
        let a = dir.join("a");
        let b = dir.join("b");
        let mut payload = vec![0xABu8; 150 * 1024];
        fs::write(&a, &payload).unwrap();
        fs::write(&b, &payload).unwrap();
        assert!(files_identical(&a, &b).unwrap());

        *payload.last_mut().unwrap() = 0xCD;
        fs::write(&b, &payload).unwrap();
        assert!(!files_identical(&a, &b).unwrap());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn managed_daemon_receives_env_and_exits_on_stdin_eof() {
        let mut managed = spawn_managed(
            Path::new("/bin/sh"),
            &[
                "-c",
                "test \"$LOOM_MANAGED_BY_APP\" = \"1\" || exit 9; cat >/dev/null",
            ],
        )
        .unwrap();
        assert!(managed.child.try_wait().unwrap().is_none());
        // Dropping stdin must cause `cat` to reach EOF and exit cleanly with 0.
        drop(managed.stdin.take());
        let status = managed.child.wait().unwrap();
        assert!(status.success(), "child exited with {status}");
    }

    #[cfg(unix)]
    #[test]
    fn stop_managed_reaps_process_that_ignores_eof() {
        let managed = spawn_managed(Path::new("/bin/sleep"), &["30"]).unwrap();
        stop_managed(managed);
    }

    #[test]
    fn daemon_stop_when_none_running_succeeds() {
        Daemon::stop().unwrap();
    }
}
