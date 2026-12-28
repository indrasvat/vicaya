//! Daemon lifecycle management utilities.

use crate::ipc::{Request, Response};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const IPC_TIMEOUT: Duration = Duration::from_secs(2);

/// Hold the exclusive state-directory lock for its socket and PID lifetime.
/// The lock file must stay at the same path even after its owner exits.
pub fn try_claim_index() -> io::Result<Option<File>> {
    let directory = crate::paths::vicaya_dir();
    fs::create_dir_all(&directory)?;
    try_claim_lock(&directory.join("daemon.lock"))
}

/// Exclude other writers even when their state directories share this cache.
pub fn claim_snapshot_directory(directory: &Path) -> crate::Result<File> {
    try_claim_lock(&directory.join(".vicaya-index.lock"))?.ok_or_else(|| {
        crate::Error::Config(format!(
            "Snapshot directory {} is already owned by another process",
            directory.display()
        ))
    })
}

fn try_claim_lock(path: &Path) -> io::Result<Option<File>> {
    let file = open_lock_file(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn when_idle(action: impl FnOnce() -> io::Result<()>) -> io::Result<bool> {
    let file = match open_lock_file(&crate::paths::vicaya_dir().join("daemon.lock")) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            action()?;
            return Ok(true);
        }
        Err(error) => return Err(error),
    };
    match file.try_lock_shared() {
        Ok(()) => {
            action()?;
            Ok(true)
        }
        Err(TryLockError::WouldBlock) => Ok(false),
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
    let response = connect_for_status()?.map(|(_, response)| response);
    if response.is_none() && !when_idle(remove_pid_file)? {
        return Err(starting());
    }
    Ok(response)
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
    if let Some((
        _,
        Response::Status {
            pid, initializing, ..
        },
    )) = connect_for_status()?
    {
        return if initializing {
            wait_for_daemon_ready(None)
        } else if pid > 0 {
            Ok(pid)
        } else {
            Err(crate::Error::Config("Daemon is already running".into()))
        };
    }
    if !when_idle(|| Ok(()))? {
        return wait_for_daemon_ready(None);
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

    wait_for_daemon_ready(Some(&mut child))
}

/// Stop the daemon gracefully.
pub fn stop_daemon() -> crate::Result<()> {
    let socket_path = crate::ipc::socket_path();
    let socket_before = fs::symlink_metadata(&socket_path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()));
    let Some((mut connection, Response::Status { reconciling, .. })) = connect_for_status()? else {
        if !when_idle(remove_pid_file)? {
            return Err(starting());
        }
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
            Err(err) if err.kind() == io::ErrorKind::NotFound && when_idle(|| Ok(()))? => {
                return Ok(())
            }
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

fn wait_for_daemon_ready(mut child: Option<&mut Child>) -> crate::Result<i32> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut announced = false;
    loop {
        let child_alive = if let Some(child) = child.as_deref_mut() {
            child.try_wait()?.is_none()
        } else {
            false
        };
        match connect_for_status()? {
            Some((
                _,
                Response::Status {
                    pid,
                    initializing,
                    startup_notice,
                    ..
                },
            )) => {
                if !announced {
                    if let Some(notice) = startup_notice {
                        eprintln!("{notice}");
                        announced = true;
                    } else if initializing {
                        eprintln!("Building the initial index…");
                        announced = true;
                    }
                }
                if !initializing {
                    if pid > 0 {
                        return Ok(pid);
                    }
                    if let Some(running_child) = child.as_deref().filter(|_| child_alive) {
                        return Ok(running_child.id() as i32);
                    }
                    return Err(unverified_daemon("Socket did not report a daemon PID"));
                }
                // The daemon is answering while it scans. The pre-bind timeout
                // does not apply to an initial scan with a live owner.
            }
            None => {
                if !child_alive && when_idle(|| Ok(()))? {
                    return Err(crate::Error::Config("Daemon exited during startup".into()));
                }
                if Instant::now() >= deadline {
                    return Err(starting());
                }
            }
            _ => return Err(unverified_daemon("Socket did not return vicaya status")),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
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

    #[test]
    fn an_owner_without_a_socket_is_starting_and_its_pid_is_preserved() {
        with_test_vicaya_dir(|dir| {
            let owner = try_claim_index().unwrap().unwrap();
            let inherited = owner.try_clone().unwrap();
            write_pid(12345).unwrap();
            assert!(status().unwrap_err().to_string().contains("index is busy"));
            assert!(dir.join("daemon.pid").exists());
            // A concurrently spawned test subprocess can still hold a duplicate
            // descriptor before exec. Release this fixture's lock explicitly.
            owner.unlock().unwrap();
            drop(owner);
            assert!(status().unwrap().is_none());
            assert!(!dir.join("daemon.pid").exists());
            drop(inherited);
        });
    }

    #[test]
    fn startup_waits_for_the_initial_index_after_the_socket_is_live() {
        use std::io::BufRead;
        use std::os::unix::net::UnixListener;

        with_test_vicaya_dir(|_| {
            let listener = UnixListener::bind(crate::ipc::socket_path()).unwrap();
            let server = std::thread::spawn(move || {
                for initializing in [true, false] {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut request = String::new();
                    BufReader::new(&stream).read_line(&mut request).unwrap();
                    assert!(matches!(Request::from_json(&request), Ok(Request::Status)));
                    let response = serde_json::json!({
                        "type": "status", "pid": 42, "indexed_files": 0,
                        "trigram_count": 0, "arena_size": 0, "last_updated": 0,
                        "initializing": initializing
                    });
                    writeln!(stream, "{response}").unwrap();
                }
            });
            assert_eq!(wait_for_daemon_ready(None).unwrap(), 42);
            server.join().unwrap();
        });
    }
}
