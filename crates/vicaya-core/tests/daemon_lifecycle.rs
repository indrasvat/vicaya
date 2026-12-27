//! Integration tests for daemon lifecycle management.
//!
//! Note: These tests use a shared mutex to ensure serial execution since they
//! all operate on the same PID file. This prevents race conditions.

use vicaya_core::daemon;

#[test]
fn pid_file_alone_does_not_identify_a_live_daemon() {
    with_test_vicaya_dir(|dir| {
        // EOF on the private stdin closes this child without signalling it.
        let mut unrelated = std::process::Command::new("/bin/cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = unrelated.id().to_string();
        let identity = std::process::Command::new("ps")
            .args(["-p", &pid, "-o", "lstart=", "-o", "command="])
            .output()
            .unwrap();
        let identity = String::from_utf8(identity.stdout).unwrap();
        assert!(
            identity.trim_end().ends_with("/bin/cat") && identity.split_whitespace().count() >= 6
        );
        let path = dir.join("daemon.pid");
        std::fs::write(&path, &pid).unwrap();
        let running = daemon::is_running();
        let stale_file_removed = !path.exists();
        // The old implementation sends SIGTERM on this path if is_running is true.
        let stop_refused = !running && daemon::stop_daemon().is_err();
        let was_alive = unrelated.try_wait().unwrap().is_none();
        drop(unrelated.stdin.take());
        unrelated.wait().unwrap();

        assert!(was_alive);
        assert!(!running && stale_file_removed && stop_refused);
    });
}

fn with_test_vicaya_dir<T>(f: impl FnOnce(&std::path::Path) -> T) -> T {
    let _lock = vicaya_core::paths::test_env_lock();
    let dir = tempfile::tempdir().expect("Should create temp dir");
    std::env::set_var("VICAYA_DIR", dir.path());

    let result = f(dir.path());

    std::env::remove_var("VICAYA_DIR");
    result
}

/// Test basic daemon lifecycle: write PID, check running, read PID, cleanup.
#[test]
fn test_daemon_pid_lifecycle() {
    with_test_vicaya_dir(|_| {
        // Clean up any existing PID file first
        let _ = daemon::remove_pid_file();
        // Initially, daemon should not be running
        assert!(
            !daemon::is_running(),
            "Daemon should not be running initially"
        );
        assert_eq!(daemon::get_pid(), None, "PID should be None initially");

        // Write a test PID
        let test_pid = 99999; // Use a PID that's unlikely to exist
        daemon::write_pid(test_pid).expect("Should write PID successfully");
        // The daemon won't actually be "running" since this is just a test PID
        // But we can verify the PID file operations work
        assert_eq!(
            std::fs::read_to_string(daemon::pid_file_path()).unwrap(),
            test_pid.to_string()
        );

        // Clean up
        daemon::remove_pid_file().expect("Should remove PID file successfully");
        assert_eq!(daemon::get_pid(), None, "PID should be None after cleanup");
    });
}

/// Test that is_running() correctly identifies a non-existent process.
#[test]
fn test_is_running_with_invalid_pid() {
    with_test_vicaya_dir(|_| {
        // Clean up any existing PID file first
        let _ = daemon::remove_pid_file();

        // Write a PID that definitely doesn't exist (very high number)
        let invalid_pid = 2147483647; // Max i32 value
        daemon::write_pid(invalid_pid).expect("Should write PID");

        // is_running should return false for a non-existent process
        assert!(
            !daemon::is_running(),
            "is_running() should return false for non-existent process"
        );

        // Clean up
        daemon::remove_pid_file().expect("Should remove PID file");
    });
}

/// Test multiple write/read cycles.
#[test]
fn test_multiple_pid_write_cycles() {
    with_test_vicaya_dir(|_| {
        // Clean up any existing PID file first
        let _ = daemon::remove_pid_file();

        // Test multiple write/read cycles
        for i in 1..=5 {
            let test_pid = 10000 + i;
            daemon::write_pid(test_pid).expect("Should write PID");

            assert_eq!(
                std::fs::read_to_string(daemon::pid_file_path()).unwrap(),
                test_pid.to_string(),
                "Should read back PID {} in cycle {}",
                test_pid,
                i
            );
        }

        // Clean up
        daemon::remove_pid_file().expect("Should remove PID file");
    });
}

/// Test PID file path generation.
#[test]
fn test_pid_file_path_format() {
    with_test_vicaya_dir(|dir| {
        let path = daemon::pid_file_path();
        assert_eq!(path, dir.join("daemon.pid"));
    });
}

/// Test removal of non-existent PID file (should not error).
#[test]
fn test_remove_nonexistent_pid_file() {
    with_test_vicaya_dir(|_| {
        // Ensure PID file doesn't exist
        let _ = daemon::remove_pid_file();

        // Removing again should not error
        let result = daemon::remove_pid_file();
        assert!(
            result.is_ok(),
            "Removing non-existent PID file should not error"
        );
    });
}

/// Test that get_pid returns None when PID file doesn't exist.
#[test]
fn test_get_pid_no_file() {
    with_test_vicaya_dir(|_| {
        // Clean up any existing PID file
        let _ = daemon::remove_pid_file();

        let pid = daemon::get_pid();
        assert_eq!(
            pid, None,
            "get_pid() should return None when file doesn't exist"
        );
    });
}

/// Test that get_pid handles corrupted PID file gracefully.
#[test]
fn test_get_pid_corrupted_file() {
    use std::fs;

    with_test_vicaya_dir(|_| {
        // Clean up any existing PID file
        let _ = daemon::remove_pid_file();

        // Write invalid content to PID file
        let pid_file = daemon::pid_file_path();
        if let Some(parent) = pid_file.parent() {
            fs::create_dir_all(parent).expect("Should create parent directory");
        }
        fs::write(&pid_file, "not-a-number").expect("Should write invalid content");

        // get_pid should return None for corrupted file
        let pid = daemon::get_pid();
        assert_eq!(
            pid, None,
            "get_pid() should return None for corrupted PID file"
        );

        // Clean up
        let _ = daemon::remove_pid_file();
    });
}

#[test]
fn invalid_pid_files_are_removed_without_a_socket() {
    with_test_vicaya_dir(|dir| {
        for claim in ["0", "-1", "not-a-number", "2147483647"] {
            let path = dir.join("daemon.pid");
            std::fs::write(&path, claim).unwrap();
            assert!(daemon::stop_daemon().is_err());
            assert!(!path.exists(), "stale PID file contained {claim}");
            assert!(!daemon::is_running());
        }
    });
}
