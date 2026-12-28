//! Daemon lifecycle management utilities.

use crate::ipc::{Request, Response};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const IPC_TIMEOUT: Duration = Duration::from_secs(2);

/// Hold the exclusive state-directory lock for the lifetime of an index writer.
/// The lock file must stay at the same path even after its owner exits.
pub fn try_claim_index() -> io::Result<Option<File>> {
    let directory = crate::paths::vicaya_dir();
    fs::create_dir_all(&directory)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join("daemon.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Get the PID file path for the daemon.
pub fn pid_file_path() -> PathBuf {
    crate::paths::pid_file_path()
}

/// Check if the daemon is currently running.
pub fn is_running() -> bool {
    matches!(status(), Ok(Some(_)))
}

/// Get the PID of the running daemon, if any.
pub fn get_pid() -> Option<i32> {
    match status().ok().flatten()? {
        Response::Status { pid, .. } if pid > 0 => Some(pid),
        _ => None,
    }
}

/// Ask this state directory's socket for status. An unresponsive socket is an error.
pub fn status() -> crate::Result<Option<Response>> {
    Ok(connect_for_status()?.map(|(_, response)| response))
}

/// Write the daemon PID to the PID file.
pub fn write_pid(pid: i32) -> std::io::Result<()> {
    let pid_file = pid_file_path();

    // Create parent directory if it doesn't exist
    if let Some(parent) = pid_file.parent() {
        fs::create_dir_all(parent)?;
    }

    fs::write(&pid_file, pid.to_string())?;
    Ok(())
}

/// Remove the PID file.
pub fn remove_pid_file() -> std::io::Result<()> {
    match fs::remove_file(pid_file_path()) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Start the daemon in the background.
pub fn start_daemon() -> crate::Result<i32> {
    if let Some(Response::Status { pid, .. }) = status()? {
        if pid > 0 {
            return Ok(pid);
        }
        return Err(crate::Error::Config("Daemon is already running".into()));
    }

    // Find the vicaya-daemon binary
    let daemon_path = find_daemon_binary()?;

    use std::os::unix::process::CommandExt;
    let mut child = Command::new(&daemon_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()?;

    wait_for_daemon_ready(&mut child)
}

/// Stop the daemon gracefully.
pub fn stop_daemon() -> crate::Result<()> {
    let socket_path = crate::ipc::socket_path();
    let socket_before = fs::symlink_metadata(&socket_path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()));
    let Some((mut connection, Response::Status { reconciling, .. })) = connect_for_status()? else {
        return Err(crate::Error::Config(
            "Daemon is not running. Run `vicaya daemon start` to start it.".into(),
        ));
    };
    let socket_after = fs::symlink_metadata(&socket_path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()));
    if socket_before != socket_after {
        return Err(unverified_daemon(
            "Daemon socket changed during verification",
        ));
    }
    // Send Shutdown on the same socket that answered Status. Neither a recycled
    // PID nor a replacement socket can redirect this request.
    if !matches!(request(&mut connection, &Request::Shutdown)?, Response::Ok) {
        return Err(unverified_daemon("Shutdown was not acknowledged"));
    }

    let deadline = Instant::now() + Duration::from_secs(if reconciling { 60 } else { 10 });
    while Instant::now() < deadline {
        match fs::symlink_metadata(&socket_path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Ok(meta) if socket_before.is_some_and(|before| before != (meta.dev(), meta.ino())) => {
                return Ok(());
            }
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(crate::Error::Ipc(
        "The daemon accepted shutdown and is still finishing work. Wait and retry `vicaya daemon status`.".into(),
    ))
}

fn connect_for_status() -> crate::Result<Option<(UnixStream, Response)>> {
    let mut stream = match UnixStream::connect(crate::ipc::socket_path()) {
        Ok(stream) => stream,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            let _idle = try_claim_index()?.ok_or_else(starting)?;
            remove_pid_file()?;
            return Ok(None);
        }
        Err(err) => return Err(unverified_daemon(err)),
    };
    stream.set_read_timeout(Some(IPC_TIMEOUT))?;
    stream.set_write_timeout(Some(IPC_TIMEOUT))?;
    match request(&mut stream, &Request::Status)? {
        response @ Response::Status { .. } => Ok(Some((stream, response))),
        _ => Err(unverified_daemon("Socket did not return vicaya status")),
    }
}

fn wait_for_daemon_ready(child: &mut Child) -> crate::Result<i32> {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        let exited = child.try_wait()?.is_some();
        // The daemon writes its PID file before entering the IPC serve loop.
        // Avoid the stale-file cleanup while this child is starting.
        if let Ok(mut stream) = UnixStream::connect(crate::ipc::socket_path()) {
            stream.set_read_timeout(Some(IPC_TIMEOUT))?;
            stream.set_write_timeout(Some(IPC_TIMEOUT))?;
            if let Ok(Response::Status {
                pid,
                startup_notice,
                ..
            }) = request(&mut stream, &Request::Status)
            {
                if pid > 0 {
                    if let Some(notice) = startup_notice {
                        eprintln!("{notice}");
                    }
                    // Another concurrent start may have bound the socket first.
                    return Ok(pid);
                }
                if !exited {
                    return Ok(child.id() as i32);
                }
            }
        }
        if exited && try_claim_index()?.is_some() {
            return Err(crate::Error::Config("Daemon exited during startup".into()));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(starting())
}

fn starting() -> crate::Error {
    crate::Error::Config(
        "The index is busy. The daemon may still be starting or an offline rebuild may be running. Wait and retry.".into(),
    )
}

fn request(stream: &mut UnixStream, request: &Request) -> crate::Result<Response> {
    let mut line = request.to_json().map_err(unverified_daemon)?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .map_err(unverified_daemon)?;
    let response = crate::ipc::read_message(&mut BufReader::new(stream))
        .map_err(unverified_daemon)?
        .ok_or_else(|| unverified_daemon("Socket closed before replying"))?;
    Response::from_json(&response).map_err(unverified_daemon)
}

fn unverified_daemon(reason: impl std::fmt::Display) -> crate::Error {
    crate::Error::Ipc(format!(
        "{reason}. Check the daemon for this state directory and retry. If it is stuck, verify its command and state directory before stopping it manually. Do not use daemon.pid to identify it."
    ))
}

/// Find the vicaya-daemon binary.
fn find_daemon_binary() -> crate::Result<PathBuf> {
    // Allow tests and advanced users to pin an exact daemon binary.
    if let Ok(path) = std::env::var("VICAYA_DAEMON_BIN") {
        let path = PathBuf::from(path);
        if path.exists() {
            return Ok(path);
        }
    }

    // Prefer a sibling `vicaya-daemon` next to the current executable (common
    // in development builds where both binaries live in `target/*/`).
    if let Ok(current) = std::env::current_exe() {
        if let Some(dir) = current.parent() {
            let candidate = dir.join(format!("vicaya-daemon{}", std::env::consts::EXE_SUFFIX));
            if candidate.exists() {
                return Ok(candidate);
            }
        }
    }

    // Try to find in PATH
    if let Ok(output) = Command::new("which").arg("vicaya-daemon").output() {
        if output.status.success() {
            let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !path.is_empty() {
                return Ok(PathBuf::from(path));
            }
        }
    }

    // Try common installation locations
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let cargo_bin = PathBuf::from(&home)
        .join(".cargo")
        .join("bin")
        .join("vicaya-daemon");

    if cargo_bin.exists() {
        return Ok(cargo_bin);
    }

    Err(crate::Error::Config(
        "Could not find vicaya-daemon binary. Please ensure it's installed.".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_test_vicaya_dir<T>(f: impl FnOnce(&std::path::Path) -> T) -> T {
        let _lock = crate::paths::test_env_lock();
        let dir = tempfile::tempdir().expect("Should create temp dir");
        std::env::set_var("VICAYA_DIR", dir.path());

        let result = f(dir.path());

        std::env::remove_var("VICAYA_DIR");
        result
    }

    #[test]
    fn test_pid_file_path() {
        with_test_vicaya_dir(|dir| {
            let path = pid_file_path();
            assert_eq!(path, dir.join("daemon.pid"));
        });
    }

    #[test]
    fn test_write_and_read_pid() {
        with_test_vicaya_dir(|_| {
            let test_pid = 12345;
            write_pid(test_pid).unwrap();

            assert_eq!(
                fs::read_to_string(pid_file_path()).unwrap(),
                test_pid.to_string()
            );

            // Cleanup
            remove_pid_file().unwrap();
        });
    }
}
